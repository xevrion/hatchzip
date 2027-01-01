//! The few choices remembered between runs. A missing or broken file is
//! never an error: the app starts with the defaults and overwrites it on the
//! next change, keeping a broken one as `settings.json.broken` first.

use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};

use anyhow::{Context, Result};
use hatchzip_core::{FileIdentity, archive::storage, session};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::platform;

pub const DEFAULT_KEEP_FREE: u64 = 2_000_000_000;

/// Names the next temporary file. The process id alone repeats after a
/// crash, and two saves on one process must not share a name either.
static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

/// `settings.json.lock`, `settings.json.<pid>.<n>.tmp` and so on.
fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .unwrap_or_else(|| OsStr::new("settings.json"))
        .to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

fn read_object(path: &Path) -> Option<Map<String, Value>> {
    let bytes = std::fs::read(path).ok()?;
    match serde_json::from_slice(&bytes).ok()? {
        Value::Object(object) => Some(object),
        _ => None,
    }
}

/// Writes the keys that changed between `before` and `new` into the object
/// another instance may have written meanwhile, and leaves the rest alone.
fn merge(before: &Map<String, Value>, new: &Map<String, Value>, disk: &mut Map<String, Value>) {
    for (key, value) in new {
        // A key this instance changed is its to write. Everything else on
        // disk may be newer than this instance.
        if before.get(key) != Some(value) {
            disk.insert(key.clone(), value.clone());
        }
    }
    // A second window may finish after the first turns history off.
    if disk.get("remember_runs") == Some(&Value::Bool(false)) {
        disk.remove("recent");
    }
    for key in before.keys() {
        // `language` and `destination_folder` vanish when set back to none,
        // so dropping one is a change like any other.
        if !new.contains_key(key) {
            disk.remove(key);
        }
    }
}

/// Light or dark, for every window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

/// What happens once an extraction completes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AfterExtracting {
    #[default]
    Nothing,
    OpenFolder,
}

/// Where an archive is extracted unless the person picks a folder for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Destination {
    /// In a folder named after the archive, next to it.
    #[default]
    NextToArchive,
    /// In a folder named after the archive, inside `destination_folder`.
    Folder,
}

/// What to do with files already at the paths an extraction writes, as the
/// command line's `--replace`, `--skip-existing` and `--keep-both` choose.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Existing {
    /// Show the prompt for each file.
    #[default]
    Ask,
    Replace,
    Skip,
    /// Keep the file and add the archive's copy beside it, numbered.
    KeepBoth,
}

/// Only the locations needed to reopen an archive or reveal its output.
/// Credentials and entry lists never belong in the settings file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentRun {
    pub archive: PathBuf,
    pub output: PathBuf,
    pub freed: u64,
    pub stopped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<FileIdentity>,
}

impl RecentRun {
    // The volume the user picked may already have been removed. Resume
    // always starts at the first volume, beside the journal.
    fn paused_identity(archive: &Path) -> Option<FileIdentity> {
        let (first, paths) = session::locate(archive).ok()?;
        let meta = first.symlink_metadata().ok()?;
        if !meta.is_file() || !paths.exists() {
            return None;
        }
        hatchzip_core::meta_identity(&first, &meta).ok()
    }

    pub(crate) fn can_continue(&self) -> bool {
        self.stopped
            && self.identity.is_some()
            && self.identity == Self::paused_identity(&self.archive)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    #[serde(deserialize_with = "true_or_default")]
    pub remember_runs: bool,
    #[serde(deserialize_with = "or_default")]
    pub recent: Vec<RecentRun>,
    #[serde(deserialize_with = "or_default")]
    pub reduce_motion: bool,
    #[serde(deserialize_with = "keep_free_or_default")]
    pub keep_free: u64,
    #[serde(deserialize_with = "or_default")]
    pub verify_first: bool,
    /// Extract without removing the archive, in the main window and from
    /// every right-click entry. Off, the right-click menu still has an entry
    /// that keeps it.
    #[serde(deserialize_with = "or_default")]
    pub keep_archive: bool,
    /// Close the right-click window once everything in it is extracted, as
    /// other extractors do. A test, a pause or a failure keeps it open.
    #[serde(deserialize_with = "true_or_default")]
    pub close_when_done: bool,
    /// One line asking for support after an extraction that frees 5 GB or
    /// more, at most once every 30 days.
    #[serde(deserialize_with = "true_or_default")]
    pub support_line: bool,
    /// The short note on what happens after a crash was shown before an
    /// in-place extraction and "Don't show this again" was left ticked.
    #[serde(deserialize_with = "or_default")]
    pub safety_note_shown: bool,
    /// The language picked in Settings: `en` or a folder name in
    /// `translations/`. `None` follows the system.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub language: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub appearance: Appearance,
    #[serde(deserialize_with = "or_default")]
    pub after_extracting: AfterExtracting,
    #[serde(deserialize_with = "or_default")]
    pub destination: Destination,
    /// Kept when `destination` goes back to next to the archive, so picking
    /// a folder again starts from the last one.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub destination_folder: Option<PathBuf>,
    #[serde(deserialize_with = "or_default")]
    pub existing_files: Existing,
    /// The What's new window after an update.
    #[serde(deserialize_with = "true_or_default")]
    pub whats_new: bool,
    /// The line on the start screen once this build is old.
    #[serde(deserialize_with = "true_or_default")]
    pub old_version_reminder: bool,
    /// The newest version that ran, to tell an update from a first install.
    /// A record, not a choice: Reset leaves it.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub last_version: Option<String>,
    /// When the old-version reminder was last shown, in Unix seconds. A
    /// record like `last_version`.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub old_version_shown: Option<u64>,
    /// Check once a day for a newer version, through the separate update
    /// helper. `None` until the app has asked, which it does once; off
    /// unless the person says yes.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub check_updates: Option<bool>,
    /// When the last check succeeded, in Unix seconds. A record.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub update_checked: Option<u64>,
    /// The newest update feed accepted, as its `published` time, passed
    /// back to the helper so an older feed is refused. A record.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub update_seen: Option<u64>,
    /// The version "Skip this version" was pressed for. A record.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "or_default"
    )]
    pub skipped_version: Option<String>,
    /// Try the saved passwords, kept in the system's password store and
    /// never here, before asking for one. Off until the person turns it on.
    #[serde(deserialize_with = "or_default")]
    pub saved_passwords: bool,
}

/// A value this version can't read, such as a choice added by a newer one,
/// falls back on its own instead of costing every other setting.
fn or_else<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    d: D,
    fallback: impl FnOnce() -> T,
) -> std::result::Result<T, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(T::deserialize(value).unwrap_or_else(|_| fallback()))
}

fn or_default<'de, D: Deserializer<'de>, T: DeserializeOwned + Default>(
    d: D,
) -> std::result::Result<T, D::Error> {
    or_else(d, T::default)
}

fn keep_free_or_default<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<u64, D::Error> {
    or_else(d, || DEFAULT_KEEP_FREE)
}

fn true_or_default<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    or_else(d, || true)
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            keep_free: DEFAULT_KEEP_FREE,
            verify_first: false,
            keep_archive: false,
            close_when_done: true,
            support_line: true,
            remember_runs: true,
            recent: Vec::new(),
            reduce_motion: false,
            safety_note_shown: false,
            language: None,
            appearance: Appearance::System,
            after_extracting: AfterExtracting::Nothing,
            destination: Destination::NextToArchive,
            destination_folder: None,
            existing_files: Existing::Ask,
            whats_new: true,
            old_version_reminder: true,
            last_version: None,
            old_version_shown: None,
            check_updates: None,
            update_checked: None,
            update_seen: None,
            skipped_version: None,
            saved_passwords: false,
        }
    }
}

/// The real settings file. Tests use their own, so they never touch it.
pub fn file() -> Option<PathBuf> {
    Some(platform::config_dir()?.join("settings.json"))
}

type Save = (Settings, Settings, PathBuf, bool);

fn write_pending(job: Option<Box<Save>>) {
    if let Some(job) = job
        && let Err(e) = job.0.save_to_inner(&job.1, &job.2, job.3)
    {
        eprintln!("hatchzip-gui: could not save settings: {e:#}");
    }
}

enum Pending {
    Write(Box<Save>),
    Flush(Sender<()>),
}
static SAVER: OnceLock<Sender<Pending>> = OnceLock::new();

/// A shell task can close its own window immediately after the last
/// extraction. Give the saved history the same chance to land as a setting.
pub(crate) fn flush() {
    if let Some(saver) = SAVER.get() {
        let (tx, rx) = channel();
        if saver.send(Pending::Flush(tx)).is_ok() {
            let _ = rx.recv_timeout(std::time::Duration::from_secs(2));
        }
    }
}

impl Settings {
    pub(crate) fn record_result(&mut self, task: &crate::task::Task, archive: &Path) {
        if !self.remember_runs || task.view.is_test || task.extracts_selection() || task.cancelled {
            return;
        }
        let Ok(archive) = std::path::absolute(archive) else {
            return;
        };
        // History still needs the same key after extraction removes the parts.
        let archive = storage::first_volume(&archive);
        if task.is_restoring() {
            if task.view.phase == crate::Phase::Done {
                self.recent.retain(|run| run.archive != archive);
            }
            return;
        }
        let stopped = task.view.phase == crate::Phase::Paused || task.resumable_failure.is_some();
        if !stopped && !task.extracted() {
            return;
        }
        let Some(output) = &task.output else { return };
        let Ok(output) = std::path::absolute(output) else {
            return;
        };
        let freed = if stopped {
            match task.remaining_archive_bytes {
                Some(remaining) => task.original.saturating_sub(remaining),
                None => self
                    .recent
                    .iter()
                    .find(|run| run.archive == archive && run.stopped)
                    .map_or(0, |run| run.freed),
            }
        } else {
            task.freed
        };
        self.remember(RecentRun {
            identity: if stopped {
                RecentRun::paused_identity(&archive)
            } else {
                None
            },
            archive,
            output,
            freed,
            stopped,
        });
    }

    fn remember(&mut self, run: RecentRun) {
        // A path that cannot be serialized must not break unrelated settings.
        if !self.remember_runs || run.archive.to_str().is_none() || run.output.to_str().is_none() {
            return;
        }
        self.recent.retain(|old| old.archive != run.archive);
        self.recent.insert(0, run);
        self.recent.truncate(3);
    }

    /// The folder archives go into, each in a folder named after it, or
    /// `None` for next to the archive. A folder that is gone, or on a drive
    /// that was unplugged, counts as none: extracting would make the path
    /// again on whatever disk holds its parent, which is not where the
    /// person asked for. Front ends check [`Settings::missing_folder`] before
    /// extracting, so this fallback is never taken without a word.
    pub fn default_folder(&self) -> Option<&Path> {
        match self.destination {
            Destination::Folder => self.destination_folder.as_deref().filter(|d| d.is_dir()),
            Destination::NextToArchive => None,
        }
    }

    /// The folder picked for "Always in a folder" when it is no longer
    /// there, as when its drive was unplugged. Callers ask before falling
    /// back: the person chose that folder, not one next to the archive.
    pub fn missing_folder(&self) -> Option<&Path> {
        match self.destination {
            Destination::Folder => self.destination_folder.as_deref().filter(|d| !d.is_dir()),
            Destination::NextToArchive => None,
        }
    }

    /// Where one compressed file (`game.img.xz`) goes whose own default,
    /// the folder its archive is in, is `next_to`: straight into the chosen
    /// default folder, not a folder named after the archive's.
    pub fn output_for_file(&self, next_to: &Path) -> PathBuf {
        self.default_folder()
            .map_or_else(|| next_to.to_path_buf(), Path::to_path_buf)
    }

    /// [`Self::output_for`] or [`Self::output_for_file`], as `one_file`
    /// says the archive extracts to.
    pub fn output_for_archive(&self, next_to: &Path, one_file: bool) -> PathBuf {
        if one_file {
            self.output_for_file(next_to)
        } else {
            self.output_for(next_to)
        }
    }

    /// Where an archive goes whose own default, a folder named after it
    /// next to it, is `next_to`.
    pub fn output_for(&self, next_to: &Path) -> PathBuf {
        match (self.default_folder(), next_to.file_name()) {
            (Some(dir), Some(name)) => dir.join(name),
            _ => next_to.to_path_buf(),
        }
    }

    /// The saved settings, or the defaults.
    pub fn saved() -> Self {
        file().map(|f| Self::load_from(&f)).unwrap_or_default()
    }

    /// Reads `path`. It is a few bytes, read once before the first window
    /// exists, so this is the one disk read on the UI thread.
    pub fn load_from(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn clears_history(&self, before: &Settings) -> bool {
        (!self.remember_runs && before.remember_runs)
            || (self.recent.is_empty() && !before.recent.is_empty())
    }

    /// Saves this state, merging the keys that changed since `before` into
    /// the file on disk. Another instance may have written the keys this one
    /// did not touch, so those stay as they are.
    pub fn save_to(&self, before: &Settings, path: &Path) -> Result<()> {
        self.save_to_inner(before, path, false)
    }

    fn save_to_inner(&self, before: &Settings, path: &Path, from_result: bool) -> Result<()> {
        if let Some(dir) = path.parent() {
            platform::create_config_dir(dir)
                .with_context(|| format!("creating {}", dir.display()))?;
        }
        // Two instances read, merge and write the same file. The lock keeps
        // one from replacing a file the other has not read yet, and it stays
        // on disk: deleting it would race the next instance opening it.
        let lock_path = beside(path, ".lock");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("opening {}", lock_path.display()))?;
        lock.lock()
            .with_context(|| format!("locking {}", lock_path.display()))?;

        let clears_history = !from_result && self.clears_history(before);
        let forget = clears_history || !self.remember_runs;
        let previous_runs = &before.recent;
        let before = serde_json::to_value(before)?;
        let new = serde_json::to_value(self)?;
        let before = before
            .as_object()
            .expect("a Settings always serializes as a JSON object");
        let new_object = new
            .as_object()
            .expect("a Settings always serializes as a JSON object");
        // A missing or broken file is replaced whole. A broken one is most
        // likely a hand edit with one typo, so a copy stays beside it for the
        // user to fix, replacing any older copy.
        let broken = beside(path, ".broken");
        // A malformed backup cannot reliably be scrubbed of private paths.
        // Never recreate it from a broken settings file during a clear.
        if forget
            && let Err(e) = std::fs::remove_file(&broken)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(e).with_context(|| format!("removing {}", broken.display()));
        }
        let mut disk = match read_object(path) {
            Some(disk) => disk,
            None if forget => new_object.clone(),
            None => {
                match std::fs::copy(path, &broken) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    r => {
                        r.with_context(|| format!("keeping a copy as {}", broken.display()))?;
                    }
                }
                new_object.clone()
            }
        };
        // Merge only this window's changes. A task finishing from an old
        // settings snapshot must not restore paths cleared by another window.
        if previous_runs != &self.recent && !clears_history {
            let mut runs: Vec<RecentRun> = disk
                .get("recent")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            runs.retain(|r| !previous_runs.contains(r) || self.recent.contains(r));
            for (i, run) in self.recent.iter().enumerate().rev() {
                let moved_up = previous_runs
                    .iter()
                    .position(|p| p == run)
                    .is_none_or(|pos| {
                        previous_runs[..pos]
                            .iter()
                            .any(|earlier| self.recent[i + 1..].contains(earlier))
                    });
                if moved_up {
                    runs.retain(|r| r.archive != run.archive);
                    runs.insert(0, run.clone());
                }
            }
            runs.truncate(3);
            let mut combined = new_object.clone();
            combined.insert("recent".into(), serde_json::to_value(runs)?);
            merge(before, &combined, &mut disk);
        } else {
            merge(before, new_object, &mut disk);
        }

        let json = serde_json::to_vec_pretty(&Value::Object(disk))?;
        // Unique per process and save: a fixed name lets one instance rename
        // another's half-written file into place.
        let tmp = beside(
            path,
            &format!(
                ".{}.{}.tmp",
                std::process::id(),
                NEXT_TMP.fetch_add(1, Ordering::Relaxed)
            ),
        );
        let mut file = platform::new_settings_file(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        let written = file.write_all(&json);
        drop(file);
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("writing {}", tmp.display()));
        }
        // Windows refuses to replace a file another program has open, and a
        // virus scanner or a backup tool briefly opens a fresh one; it is
        // closed again within milliseconds.
        let mut tries = 0;
        let renamed = loop {
            match std::fs::rename(&tmp, path) {
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && tries < 10 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                r => break r,
            }
        };
        if let Err(e) = renamed {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("replacing {}", path.display()));
        }
        Ok(())
    }

    /// Saves to `path` on a background thread, with the state `before` as
    /// the baseline for what this change wrote. Saves are queued in order, so
    /// the last change always wins.
    pub fn save(&self, before: &Settings, path: &Path) {
        self.save_inner(before, path, false);
    }

    /// Like [`Settings::save`], for a single task result recorded via
    /// [`Settings::record_result`]: removing the last entry on restore merges
    /// only that removal instead of clearing runs saved by another window.
    pub(crate) fn save_recorded(&self, before: &Settings, path: &Path) {
        self.save_inner(before, path, true);
    }

    fn save_inner(&self, before: &Settings, path: &Path, from_result: bool) {
        if self == before {
            return;
        }
        let saver = SAVER.get_or_init(|| {
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                while let Ok(pending) = rx.recv() {
                    let mut job: Option<Box<Save>> = None;
                    // Coalesce changes for one file up to the next flush.
                    for request in std::iter::once(pending).chain(rx.try_iter()) {
                        match request {
                            Pending::Write(next) => {
                                let prev_clears = job
                                    .as_ref()
                                    .is_some_and(|p| !p.3 && p.0.clears_history(&p.1));
                                let next_clears = !next.3 && next.0.clears_history(&next.1);
                                if let Some(previous) = job.as_mut()
                                    && previous.2 == next.2
                                    && previous.3 == next.3
                                    // A clear must reach disk even if another run finishes immediately.
                                    && !prev_clears
                                    && !next_clears
                                {
                                    previous.0 = next.0;
                                } else {
                                    write_pending(job.replace(next));
                                }
                            }
                            Pending::Flush(finished) => {
                                write_pending(job.take());
                                let _ = finished.send(());
                            }
                        }
                    }
                    write_pending(job);
                }
            });
            tx
        });
        let save = (
            self.clone(),
            before.clone(),
            path.to_path_buf(),
            from_result,
        );
        let _ = saver.send(Pending::Write(Box::new(save)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Temporary files write beside the destination; the lock file is not one.
    fn temp_files_next_to(path: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|entry| entry.extension().is_some_and(|ext| ext == "tmp"))
            .collect()
    }

    #[test]
    fn history_resolves_both_paths_before_saving() {
        let mut settings = Settings::default();
        let mut task =
            crate::task::Task::extract("Tool.app.zip", Some(Path::new("Tool.app")), false);
        task.view.phase = crate::Phase::Done;
        settings.record_result(&task, Path::new("Tool.app.zip"));
        let run = &settings.recent[0];
        assert_eq!(run.archive, std::path::absolute("Tool.app.zip").unwrap());
        assert_eq!(run.output, std::path::absolute("Tool.app").unwrap());
    }

    #[test]
    fn clearing_or_disabling_history_removes_even_a_broken_backup() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        let broken = beside(&file, ".broken");
        let mut before = Settings::default();
        let mut task = crate::task::Task::extract("private.zip", Some(Path::new("private")), false);
        task.view.phase = crate::Phase::Done;
        before.record_result(&task, Path::new("private.zip"));
        for remember_runs in [true, false] {
            std::fs::write(&broken, b"old private paths").unwrap();
            if remember_runs {
                before.save_to(&Settings::default(), &file).unwrap();
            } else {
                std::fs::write(&file, b"{ broken private paths").unwrap();
            }
            let cleared = Settings {
                remember_runs,
                ..Settings::default()
            };
            cleared.save_to(&before, &file).unwrap();
            assert!(!broken.exists());
            assert!(!std::fs::read_to_string(&file).unwrap().contains("private"));
        }
    }

    #[test]
    fn recent_runs_are_bounded_and_replace_a_resumed_archive() {
        let mut settings = Settings::default();
        for id in [1, 2, 3, 4, 2] {
            settings.remember(RecentRun {
                archive: format!("{id}.zip").into(),
                output: format!("folder{id}").into(),
                freed: id,
                stopped: false,
                identity: None,
            });
        }
        let bytes = serde_json::to_vec(&settings).unwrap();
        let saved: Settings = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            saved.recent.iter().map(|r| r.freed).collect::<Vec<_>>(),
            [2, 4, 3]
        );
        settings.remember_runs = false;
        settings.recent.clear();
        settings.remember(saved.recent[0].clone());
        assert!(settings.recent.is_empty());
    }

    #[test]
    fn another_window_cannot_bring_back_cleared_paths() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        let mut before = Settings::default();
        before.remember(RecentRun {
            archive: "old.zip".into(),
            output: "old".into(),
            freed: 10,
            stopped: false,
            identity: None,
        });
        before.save_to(&Settings::default(), &file).unwrap();
        Settings::default().save_to(&before, &file).unwrap();
        let mut task = before.clone();
        task.remember(RecentRun {
            archive: "new.zip".into(),
            output: "new".into(),
            freed: 20,
            stopped: false,
            identity: None,
        });
        task.save_to(&before, &file).unwrap();
        let saved = Settings::load_from(&file);
        assert_eq!(saved.recent, task.recent[..1]);
    }

    #[test]
    fn disabling_history_wins_over_a_second_window_finishing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        let before = Settings::default();
        let mut task = before.clone();
        let mut preferences = before.clone();
        preferences.remember_runs = false;
        preferences.save_to(&before, &file).unwrap();
        task.remember(RecentRun {
            archive: "a.zip".into(),
            output: "a".into(),
            freed: 100,
            stopped: false,
            identity: None,
        });
        task.save(&before, &file);
        flush();
        let saved = Settings::load_from(&file);
        assert!(!saved.remember_runs);
        assert!(saved.recent.is_empty());
    }

    #[test]
    fn settings_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep/hatchzip/settings.json");
        let s = Settings {
            keep_free: 500_000_000,
            verify_first: true,
            keep_archive: true,
            close_when_done: false,
            support_line: false,
            remember_runs: false,
            recent: Vec::new(),
            reduce_motion: true,
            safety_note_shown: true,
            language: Some("zh_CN".into()),
            appearance: Appearance::Dark,
            after_extracting: AfterExtracting::OpenFolder,
            destination: Destination::Folder,
            destination_folder: Some(dir.path().join("Extracted")),
            existing_files: Existing::Skip,
            whats_new: false,
            old_version_reminder: false,
            last_version: Some("0.2.0".into()),
            old_version_shown: Some(1_800_000_000),
            check_updates: Some(true),
            update_checked: Some(1_800_000_100),
            update_seen: Some(1_799_000_000),
            skipped_version: Some("0.2.1".into()),
            saved_passwords: true,
        };
        s.save_to(&Settings::default(), &path).unwrap();
        assert_eq!(Settings::load_from(&path), s);
        assert!(
            temp_files_next_to(&path).is_empty(),
            "left {:?}",
            temp_files_next_to(&path)
        );
        let json = std::fs::read_to_string(&path).unwrap();
        for written in [
            r#""appearance": "dark""#,
            r#""after_extracting": "open_folder""#,
            r#""destination": "folder""#,
            r#""existing_files": "skip""#,
        ] {
            assert!(json.contains(written), "{written} in {json}");
        }
        // Every other choice survives the trip too.
        let mut before = s;
        for (appearance, after, existing) in [
            (
                Appearance::Light,
                AfterExtracting::Nothing,
                Existing::Replace,
            ),
            (
                Appearance::System,
                AfterExtracting::Nothing,
                Existing::KeepBoth,
            ),
            (Appearance::System, AfterExtracting::Nothing, Existing::Ask),
        ] {
            let s = Settings {
                appearance,
                after_extracting: after,
                existing_files: existing,
                ..Settings::default()
            };
            s.save_to(&before, &path).unwrap();
            assert_eq!(Settings::load_from(&path), s);
            before = s;
        }
        let json = std::fs::read_to_string(&path).unwrap();
        assert!(!json.contains("keep_both"), "{json}");
        Settings {
            existing_files: Existing::KeepBoth,
            ..Settings::default()
        }
        .save_to(&before, &path)
        .unwrap();
        let json = std::fs::read_to_string(&path).unwrap();
        assert!(json.contains(r#""existing_files": "keep_both""#), "{json}");
    }

    #[test]
    fn saves_from_two_instances_keep_both_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let base = Settings::default();
        base.save_to(&base, &path).unwrap();

        // Two running windows, each with the state it loaded at startup.
        let loaded = Settings::load_from(&path);
        let mut first = loaded.clone();
        let mut second = loaded.clone();

        first.language = Some("zh_CN".into());
        first.save_to(&loaded, &path).unwrap();

        second.appearance = Appearance::Dark;
        second.save_to(&loaded, &path).unwrap();

        let saved = Settings::load_from(&path);
        assert_eq!(saved.language.as_deref(), Some("zh_CN"));
        assert_eq!(saved.appearance, Appearance::Dark);
    }

    #[test]
    fn clearing_a_choice_keeps_another_instances_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let base = Settings {
            language: Some("es".into()),
            ..Settings::default()
        };
        base.save_to(&Settings::default(), &path).unwrap();

        let loaded = Settings::load_from(&path);
        let mut first = loaded.clone();
        let mut second = loaded.clone();

        second.appearance = Appearance::Dark;
        second.save_to(&loaded, &path).unwrap();

        // Back to following the system: the key goes, but only that key.
        first.language = None;
        first.save_to(&loaded, &path).unwrap();

        let saved = Settings::load_from(&path);
        assert_eq!(saved.language, None);
        assert_eq!(saved.appearance, Appearance::Dark);
        let json = std::fs::read_to_string(&path).unwrap();
        assert!(!json.contains("language"), "{json}");
    }

    #[test]
    fn a_broken_file_is_replaced_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let mut s = Settings::load_from(&path);
        s.appearance = Appearance::Dark;
        s.save_to(&Settings::default(), &path).unwrap();
        assert_eq!(Settings::load_from(&path), s);
        let json: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(json.is_object(), "{json}");
    }

    #[test]
    fn a_broken_file_is_kept_beside_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let broken = dir.path().join("settings.json.broken");
        std::fs::write(&broken, b"an older copy").unwrap();
        std::fs::write(&path, b"{ \"appearance\": \"dark\", }").unwrap();
        Settings::default()
            .save_to(&Settings::default(), &path)
            .unwrap();
        assert_eq!(
            std::fs::read(&broken).unwrap(),
            b"{ \"appearance\": \"dark\", }"
        );
        // The file now parses, so the next save leaves the copy alone.
        Settings::default()
            .save_to(&Settings::default(), &path)
            .unwrap();
        assert_eq!(
            std::fs::read(&broken).unwrap(),
            b"{ \"appearance\": \"dark\", }"
        );
    }

    #[test]
    fn a_missing_file_leaves_no_broken_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        Settings::default()
            .save_to(&Settings::default(), &path)
            .unwrap();
        assert!(!dir.path().join("settings.json.broken").exists());
    }

    #[test]
    fn a_failed_save_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the file belongs: the temporary file is written
        // beside it, and renaming over a directory fails on every system.
        let path = dir.path().join("settings.json");
        std::fs::create_dir(&path).unwrap();
        Settings::default()
            .save_to(&Settings::default(), &path)
            .unwrap_err();
        assert!(
            temp_files_next_to(&path).is_empty(),
            "left {:?}",
            temp_files_next_to(&path)
        );
    }

    #[test]
    fn the_defaults_write_no_folder_or_language() {
        // Absent and `null` mean the same, so the file only names a folder
        // or a language someone chose.
        let json = serde_json::to_string(&Settings::default()).unwrap();
        assert!(!json.contains("destination_folder"), "{json}");
        assert!(!json.contains("language"), "{json}");
    }

    #[test]
    fn unreadable_values_fall_back_one_by_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        // Choices from a newer version, and values of the wrong type: each
        // gets its default, and the rest of the file still counts.
        std::fs::write(
            &path,
            br#"{
                "keep_free": "lots",
                "verify_first": true,
                "keep_archive": 3,
                "close_when_done": null,
                "language": 7,
                "appearance": "sepia",
                "after_extracting": "open_both",
                "destination": "cloud",
                "destination_folder": 12,
                "existing_files": "rename"
            }"#,
        )
        .unwrap();
        assert_eq!(
            Settings::load_from(&path),
            Settings {
                verify_first: true,
                ..Settings::default()
            }
        );
        std::fs::write(
            &path,
            br#"{"appearance": "light", "existing_files": "replace", "keep_free": 0}"#,
        )
        .unwrap();
        let s = Settings::load_from(&path);
        assert_eq!(s.appearance, Appearance::Light);
        assert_eq!(s.existing_files, Existing::Replace);
        assert_eq!(s.keep_free, 0);
        // Keep both reads back, and the older choices beside it are untouched.
        std::fs::write(
            &path,
            br#"{"existing_files": "keep_both", "verify_first": true}"#,
        )
        .unwrap();
        let s = Settings::load_from(&path);
        assert_eq!(s.existing_files, Existing::KeepBoth);
        assert!(s.verify_first);
    }

    #[test]
    fn the_default_destination_names_a_folder_after_the_archive() {
        let next_to = Path::new("/home/me/Downloads/game");
        let dir = tempfile::tempdir().unwrap();
        let mut s = Settings::default();
        assert_eq!(s.output_for(next_to), next_to);
        // A folder chosen once and then turned off is remembered, not used.
        s.destination_folder = Some(dir.path().to_path_buf());
        assert_eq!(s.default_folder(), None);
        assert_eq!(s.output_for(next_to), next_to);
        s.destination = Destination::Folder;
        assert_eq!(s.output_for(next_to), dir.path().join("game"));
        // Always in a folder, with none chosen yet: next to the archive.
        s.destination_folder = None;
        assert_eq!(s.output_for(next_to), next_to);
    }

    #[test]
    fn one_compressed_file_goes_straight_into_the_default_folder() {
        let next_to = Path::new("/home/me/Downloads");
        let dir = tempfile::tempdir().unwrap();
        let mut s = Settings::default();
        assert_eq!(s.output_for_archive(next_to, true), next_to);
        s.destination = Destination::Folder;
        s.destination_folder = Some(dir.path().to_path_buf());
        assert_eq!(s.output_for_archive(next_to, true), dir.path());
        assert_eq!(
            s.output_for_archive(next_to, false),
            dir.path().join("Downloads")
        );
    }

    #[test]
    fn a_default_folder_that_is_gone_falls_back_to_next_to_the_archive() {
        let next_to = Path::new("/home/me/Downloads/game");
        let dir = tempfile::tempdir().unwrap();
        let s = Settings {
            destination: Destination::Folder,
            destination_folder: Some(dir.path().to_path_buf()),
            ..Settings::default()
        };
        assert_eq!(s.output_for(next_to), dir.path().join("game"));
        assert_eq!(s.missing_folder(), None);
        let gone = dir.path().to_path_buf();
        drop(dir);
        assert_eq!(s.default_folder(), None);
        assert_eq!(s.missing_folder(), Some(gone.as_path()));
        assert_eq!(s.output_for(next_to), next_to);
        // The choice itself is kept, for when the drive comes back.
        assert_eq!(s.destination, Destination::Folder);
        assert!(s.destination_folder.is_some());
    }

    #[test]
    fn missing_or_broken_files_give_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert_eq!(Settings::load_from(&path), Settings::default());
        std::fs::write(&path, b"{ not json").unwrap();
        assert_eq!(Settings::load_from(&path), Settings::default());
        // A file from another version keeps what it has in common.
        std::fs::write(&path, br#"{"verify_first": true, "theme": "dark"}"#).unwrap();
        assert_eq!(
            Settings::load_from(&path),
            Settings {
                verify_first: true,
                ..Settings::default()
            }
        );
        // Files saved before keeping the archive was a choice remove it, as
        // that version always did. Closing when done is new, so it is on.
        std::fs::write(&path, br#"{"keep_free": 0, "verify_first": false}"#).unwrap();
        assert!(!Settings::load_from(&path).keep_archive);
        assert!(Settings::load_from(&path).close_when_done);
        assert_eq!(Settings::load_from(&path).language, None);
        std::fs::write(&path, br#"{"language": "hi"}"#).unwrap();
        assert_eq!(Settings::load_from(&path).language.as_deref(), Some("hi"));
        // A file from before the Settings window has none of its choices;
        // each starts at the default, which is how the app behaved then.
        std::fs::write(
            &path,
            br#"{"keep_free": 500000000, "verify_first": true, "keep_archive": true, "close_when_done": false, "language": "es"}"#,
        )
        .unwrap();
        let old = Settings::load_from(&path);
        assert_eq!(
            old,
            Settings {
                keep_free: 500_000_000,
                verify_first: true,
                keep_archive: true,
                close_when_done: false,
                language: Some("es".into()),
                ..Settings::default()
            }
        );
        assert_eq!(old.appearance, Appearance::System);
        assert_eq!(old.after_extracting, AfterExtracting::Nothing);
        // Settings saved before the switch existed keep the line on.
        assert!(old.support_line);
        assert_eq!(old.destination, Destination::NextToArchive);
        assert_eq!(old.existing_files, Existing::Ask);
        // Both notices are new, so they start on, with nothing recorded.
        assert!(old.whats_new && old.old_version_reminder);
        assert_eq!(old.last_version, None);
        assert_eq!(old.old_version_shown, None);
        // Update checks stay off until the app has asked.
        assert_eq!(old.check_updates, None);
    }

    #[test]
    fn restoring_last_recent_run_keeps_runs_saved_by_another_window() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        let a = dir.path().join("a.zip");
        let b = dir.path().join("b.zip");
        let mut window1_before = Settings::default();
        let mut paused = crate::task::Task::extract("a.zip", Some(&dir.path().join("a")), false);
        paused.view.phase = crate::Phase::Paused;
        window1_before.record_result(&paused, &a);
        window1_before.save_to(&Settings::default(), &file).unwrap();

        let mut window2 = Settings::load_from(&file);
        let window2_before = window2.clone();
        let mut done_b = crate::task::Task::extract("b.zip", Some(&dir.path().join("b")), false);
        done_b.view.phase = crate::Phase::Done;
        window2.record_result(&done_b, &b);
        window2.save_to(&window2_before, &file).unwrap();

        let mut window1 = window1_before.clone();
        let mut restored = crate::task::Task::restore("a.zip");
        restored.view.phase = crate::Phase::Done;
        window1.record_result(&restored, &a);
        assert!(window1.recent.is_empty());
        window1.save_recorded(&window1_before, &file);
        flush();

        let saved = Settings::load_from(&file);
        assert_eq!(saved.recent.len(), 1);
        assert_eq!(saved.recent[0].archive, std::path::absolute(&b).unwrap());
    }

    #[test]
    fn re_extracting_an_identical_recent_run_persists_new_order() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        let a = dir.path().join("a.zip");
        let b = dir.path().join("b.zip");
        let mut before = Settings::default();
        let mut done_b = crate::task::Task::extract("b.zip", Some(&dir.path().join("b")), true);
        done_b.view.phase = crate::Phase::Done;
        before.record_result(&done_b, &b);
        let mut done_a = crate::task::Task::extract("a.zip", Some(&dir.path().join("a")), true);
        done_a.view.phase = crate::Phase::Done;
        before.record_result(&done_a, &a);
        before.save_to(&Settings::default(), &file).unwrap();

        let mut after = before.clone();
        after.record_result(&done_b, &b);
        after.save_to(&before, &file).unwrap();

        let saved = Settings::load_from(&file);
        assert_eq!(
            saved
                .recent
                .iter()
                .map(|r| r.archive.clone())
                .collect::<Vec<_>>(),
            vec![
                std::path::absolute(&b).unwrap(),
                std::path::absolute(&a).unwrap(),
            ]
        );
    }

    #[test]
    fn split_archive_volumes_update_and_remove_the_same_recent_run() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("game.zip.001");
        let second = dir.path().join("game.zip.002");
        let out = dir.path().join("game");
        let mut settings = Settings::default();

        let mut paused = crate::task::Task::extract("game.zip.002", Some(&out), false);
        paused.view.phase = crate::Phase::Paused;
        settings.record_result(&paused, &second);
        assert_eq!(settings.recent.len(), 1);
        assert_eq!(
            settings.recent[0].archive,
            std::path::absolute(&first).unwrap()
        );

        let mut restored = crate::task::Task::restore("game.zip.001");
        restored.view.phase = crate::Phase::Done;
        settings.record_result(&restored, &first);
        assert!(settings.recent.is_empty());
    }

    #[test]
    fn cancelled_or_early_failed_resume_keeps_saved_freed_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("secret.zip");
        let out = dir.path().join("secret");
        let mut settings = Settings::default();

        let mut paused = crate::task::Task::extract("secret.zip", Some(&out), false);
        paused.view.phase = crate::Phase::Paused;
        paused.original = 10_000;
        paused.remaining_archive_bytes = Some(4_000);
        settings.record_result(&paused, &archive);
        assert_eq!(settings.recent[0].freed, 6_000);

        // Cancelling the password prompt must not touch the saved run.
        let mut cancelled = crate::task::Task::extract("secret.zip", Some(&out), false);
        cancelled.cancelled = true;
        cancelled.resumable_failure = Some("cancelled".into());
        settings.record_result(&cancelled, &archive);
        assert_eq!(settings.recent[0].freed, 6_000);

        // Failing before Working starts (remaining_archive_bytes is None)
        // must keep the previously recorded freed bytes.
        let mut early_fail = crate::task::Task::extract("secret.zip", Some(&out), false);
        early_fail.resumable_failure = Some("wrong password".into());
        settings.record_result(&early_fail, &archive);
        assert_eq!(settings.recent[0].freed, 6_000);
        assert!(settings.recent[0].stopped);
    }
}
