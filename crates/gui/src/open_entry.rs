//! Stage a single regular document or media file without changing the archive.

use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tempfile::TempDir;

use crate::{drag, platform};

pub(crate) const PREVIEW_PREFIX: &str = "hatchzip-preview-";
const PREVIEW_LOCK: &str = ".in-use";

#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Plan(PathBuf);

pub(crate) fn is_supported(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "txt"
                    | "md"
                    | "log"
                    | "csv"
                    | "pdf"
                    | "docx"
                    | "xlsx"
                    | "pptx"
                    | "odt"
                    | "ods"
                    | "odp"
                    | "epub"
                    | "jpg"
                    | "jpeg"
                    | "png"
                    | "gif"
                    | "webp"
                    | "bmp"
                    | "avif"
                    | "tif"
                    | "tiff"
                    | "heic"
                    | "mp3"
                    | "wav"
                    | "flac"
                    | "m4a"
                    | "aac"
                    | "ogg"
                    | "opus"
                    | "mp4"
                    | "mkv"
                    | "mov"
                    | "avi"
                    | "webm"
                    | "mpeg"
                    | "mpg"
            )
        })
}

impl Plan {
    pub(crate) fn for_entry(entry: PathBuf) -> Option<Self> {
        if !is_supported(&entry)
            || !entry.components().all(|part| {
                matches!(part, Component::Normal(name)
                    if !name.to_string_lossy().contains(platform::NAME_REFUSED_CHARS))
            })
        {
            return None;
        }
        Some(Self(entry))
    }
}

/// Keep the copy until HatchZip quits so the viewer can still use it.
pub(crate) struct Staged {
    // Release the lock before the temporary directory deletes it.
    _lock: File,
    work: TempDir,
    entry: PathBuf,
    len: u64,
}

pub(crate) fn stage(source: &drag::Source, plan: &Plan, stop: &AtomicBool) -> Result<Staged> {
    let work =
        platform::new_preview_dir().context("creating a temporary folder for the preview")?;
    let lock = lock_preview(work.path()).context("locking the temporary preview folder")?;
    drag::extract_one(source, &plan.0, work.path(), stop)?;
    if stop.load(Ordering::Acquire) {
        bail!("the temporary extraction stopped");
    }
    // Joined part by part: Windows hands `out\folder/a.txt` to the viewer
    // as is, and a viewer may take `folder/a.txt` for one name.
    let entry = drag::extracted(work.path(), &plan.0);
    let meta = entry
        .symlink_metadata()
        .context("checking the preview file")?;
    if !meta.is_file() || !inside(&entry, work.path()) {
        bail!("the preview is not a regular file in the temporary folder");
    }
    platform::copy_download_mark(&source.archive, &entry)?;
    platform::mark_preview_readonly(&entry).context("making the temporary copy read-only")?;
    Ok(Staged {
        _lock: lock,
        work,
        entry,
        len: meta.len(),
    })
}

pub(crate) fn lock_preview(dir: &Path) -> io::Result<File> {
    let lock = File::create_new(dir.join(PREVIEW_LOCK))?;
    lock.lock()?;
    Ok(lock)
}

/// Another instance opening must leave previews held by a running instance alone.
pub(crate) fn preview_is_unlocked(dir: &Path) -> bool {
    let lock = dir.join(PREVIEW_LOCK);
    match lock.symlink_metadata() {
        Ok(meta) if meta.is_file() => File::open(lock).is_ok_and(|lock| lock.try_lock().is_ok()),
        Err(err) => err.kind() == ErrorKind::NotFound,
        Ok(_) => false,
    }
}

fn inside(file: &Path, root: &Path) -> bool {
    file.canonicalize()
        .and_then(|file| root.canonicalize().map(|root| file.starts_with(root)))
        .unwrap_or(false)
}

impl Staged {
    pub(crate) fn path(&self) -> &Path {
        &self.entry
    }

    pub(crate) fn can_reuse(&self) -> bool {
        self.entry
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().readonly())
            && inside(&self.entry, self.work.path())
    }

    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Deletes the copy now. False while a viewer still holds it open, which
    /// Windows refuses to delete under it.
    pub(crate) fn remove(&self) -> bool {
        self.remove_file();
        self.entry
            .symlink_metadata()
            .is_err_and(|err| err.kind() == ErrorKind::NotFound)
    }

    fn remove_file(&self) {
        // Windows may refuse to delete a read-only file. Only adjust
        // permissions on the regular copy in the directory we created.
        if self
            .entry
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file())
            && inside(&self.entry, self.work.path())
        {
            platform::remove_preview_file(&self.entry);
        }
    }
}

/// Copies a viewer may still have open are kept after their archive closes,
/// but not all of them for the whole session: previewing a few large videos
/// from several archives would otherwise fill the temporary folder, which is
/// in memory on many Linux systems. A viewer is rarely showing more than the
/// last few previews, so three are kept, and older ones go first while the
/// kept ones add up to more than 2 GiB. The newest stays whatever its size,
/// since it is the one most likely on screen.
const KEEP_COPIES: usize = 3;
const KEEP_BYTES: u64 = 2 << 30;
/// Copies of the open archive are kept for reopening the same entry without
/// extracting it again, but opening many entries in turn would otherwise keep
/// them all until the archive closes. Beyond 32, or the size cap, the least
/// recently opened ones join the retained copies above, but only once
/// `OPEN_GRACE` has passed since they went to a viewer: on macOS and Linux
/// nothing stops a delete under a viewer that still shows the file and may
/// read it again by its path.
pub(crate) const KEEP_OPEN: usize = 32;
const OPEN_GRACE: Duration = Duration::from_secs(15 * 60);
/// A viewer may not have read the file yet a moment after it was launched,
/// and only Windows refuses to delete a file under it.
const GRACE: Duration = Duration::from_secs(60);

/// A staged copy and when it last went to a viewer.
pub(crate) struct Opened {
    pub(crate) copy: Arc<Staged>,
    pub(crate) at: Instant,
}

impl Opened {
    /// Deletes the copy unless it went to a viewer within `GRACE` of `now`,
    /// another thread still holds it to hand to a viewer, or a viewer holds
    /// it open. False keeps it to try again next time.
    pub(crate) fn try_remove(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.at) >= GRACE
            && Arc::strong_count(&self.copy) == 1
            && self.copy.remove()
    }
}

/// How many of `copies`, oldest first, are beyond `keep` copies or
/// `KEEP_BYTES` in all. The newest is never counted.
pub(crate) fn over_cap<T>(copies: &[T], len: impl Fn(&T) -> u64, keep: usize) -> usize {
    let mut total: u64 = copies.iter().map(&len).sum();
    let mut count = copies.len();
    let mut over = 0;
    while count > 1 && (count > keep || total > KEEP_BYTES) {
        total -= len(&copies[over]);
        count -= 1;
        over += 1;
    }
    over
}

/// Notes `copy` as the most recently opened for `key` in `open`, least
/// recently opened first, and returns the copies that leave it: the one it
/// replaces, and those beyond `KEEP_OPEN` or the size cap that went to a
/// viewer at least `OPEN_GRACE` before `now`.
pub(crate) fn keep_open<K: PartialEq>(
    open: &mut Vec<(K, Opened)>,
    key: K,
    copy: Arc<Staged>,
    now: Instant,
) -> Vec<Opened> {
    let mut out = Vec::new();
    if let Some(index) = open.iter().position(|(open, _)| *open == key) {
        let (_, previous) = open.remove(index);
        if !Arc::ptr_eq(&previous.copy, &copy) {
            out.push(previous);
        }
    }
    open.push((key, Opened { copy, at: now }));
    let over = over_cap(open, |(_, open)| open.copy.len(), KEEP_OPEN);
    let mut kept = Vec::with_capacity(open.len());
    for (index, (key, copy)) in open.drain(..).enumerate() {
        if index < over && now.saturating_duration_since(copy.at) >= OPEN_GRACE {
            out.push(copy);
        } else {
            kept.push((key, copy));
        }
    }
    *open = kept;
    out
}

/// Tries to delete the retained copies, oldest first, beyond what
/// `KEEP_COPIES` and `KEEP_BYTES` allow. `remove` returns false for a
/// copy still in use, which stays in `copies` to try again next time.
pub(crate) fn prune_retained<T>(
    copies: &mut Vec<T>,
    len: impl Fn(&T) -> u64,
    mut remove: impl FnMut(&T) -> bool,
) {
    let over = over_cap(copies, len, KEEP_COPIES);
    let mut index = 0;
    copies.retain(|copy| {
        index += 1;
        index > over || !remove(copy)
    });
}

impl Drop for Staged {
    fn drop(&mut self) {
        self.remove_file();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_zip(dir: &Path) -> PathBuf {
        let path = dir.join("docs.zip");
        let mut w = zip::ZipWriter::new(File::create(&path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        w.add_directory("docs/", opts).unwrap();
        w.add_directory("docs/notes.txt/", opts).unwrap();
        w.start_file("docs/inner/report.txt", opts).unwrap();
        w.write_all(b"quarterly\n").unwrap();
        w.add_symlink("docs/link.txt", "inner/report.txt", opts)
            .unwrap();
        w.finish().unwrap();
        path
    }

    fn source(archive: &Path) -> drag::Source {
        drag::Source {
            archive: archive.to_path_buf(),
            password: None,
            keep_free: 0,
            names: None,
        }
    }

    fn stage_entry(archive: &Path, entry: &str) -> Result<Staged> {
        let plan = Plan::for_entry(entry.into()).unwrap();
        stage(&source(archive), &plan, &AtomicBool::new(false))
    }

    #[test]
    fn a_nested_entry_is_staged_read_only_by_a_path_of_plain_parts() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let before = std::fs::read(&archive).unwrap();
        let staged = stage_entry(&archive, "docs/inner/report.txt").unwrap();
        let path = staged.path().to_path_buf();
        assert_eq!(std::fs::read(&path).unwrap(), b"quarterly\n");
        assert!(path.symlink_metadata().unwrap().permissions().readonly());
        assert!(inside(&path, staged.work.path()), "{}", path.display());
        assert!(staged.can_reuse());
        // Windows reads either separator when it splits a path itself, so
        // the text is what shows a mixed one, as the viewer receives it.
        let other = if std::path::MAIN_SEPARATOR == '/' {
            '\\'
        } else {
            '/'
        };
        assert!(
            !path.to_string_lossy().contains(other),
            "{}",
            path.display()
        );
        assert_eq!(
            std::fs::read(&archive).unwrap(),
            before,
            "the archive is kept"
        );
        drop(staged);
        assert!(!path.exists(), "the copy goes with the preview");
    }

    #[test]
    fn a_folder_or_a_link_is_not_staged() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let err = stage_entry(&archive, "docs/notes.txt").err().unwrap();
        assert_eq!(
            err.to_string(),
            "docs/notes.txt is a folder; only a file can be opened"
        );
        let err = stage_entry(&archive, "docs/link.txt").err().unwrap();
        assert_eq!(
            err.to_string(),
            "docs/link.txt is a link; open the file it points to instead"
        );
    }

    #[test]
    fn a_partially_extracted_archive_is_not_staged() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let (_, beside) = hatchzip_core::session::locate(&archive).unwrap();
        std::fs::write(&beside.journal, b"{}").unwrap();
        let err = stage_entry(&archive, "docs/inner/report.txt")
            .err()
            .unwrap();
        assert!(err.to_string().contains("partially extracted"), "{err:#}");
        assert_eq!(std::fs::read(&beside.journal).unwrap(), b"{}");
    }

    #[test]
    fn accepts_supported_extensions_only() {
        for path in ["folder/readme.TXT", "photo.PNG", "audio.ogg"] {
            assert!(Plan::for_entry(path.into()).is_some());
        }
        for path in [
            "program.exe",
            "installer.MSI",
            "shortcut.lnk",
            "script.sh",
            "item.html",
            "notes.RTF",
            "macro.doc",
            "macro.xls",
            "macro.ppt",
        ] {
            assert!(Plan::for_entry(path.into()).is_none());
        }
    }

    #[test]
    fn refuses_paths_that_can_leave_the_preview_folder() {
        for path in [
            "../a.txt",
            "folder/../../a.txt",
            "folder/../a.txt",
            "./a.txt",
            "/a.txt",
        ] {
            assert!(Plan::for_entry(path.into()).is_none(), "{path}");
        }
    }

    #[test]
    fn refuses_an_unlisted_type_even_in_a_safe_folder() {
        for path in ["folder/notes", "folder/notes.", "folder/notes.txt.exe"] {
            assert!(Plan::for_entry(path.into()).is_none(), "{path}");
        }
    }

    #[test]
    fn a_colon_is_a_plain_character_only_where_the_system_allows_it() {
        let colon = ["notes: 2024.txt", "folder/a:b.png", "C:a.txt"];
        let windows = std::env::consts::OS == "windows";
        for path in colon {
            assert_eq!(Plan::for_entry(path.into()).is_none(), windows, "{path}");
        }
        for c in platform::NAME_REFUSED_CHARS {
            let path = format!("folder/a{c}b.txt");
            assert!(Plan::for_entry(path.clone().into()).is_none(), "{path}");
        }
    }

    const MIB: u64 = 1 << 20;

    /// Prunes copies named by number and size, oldest first, removing all
    /// but those in `busy`. Returns the removal attempts and what is left.
    fn prune(copies: &[(u32, u64)], busy: &[u32]) -> (Vec<u32>, Vec<u32>) {
        let mut copies = copies.to_vec();
        let mut tried = Vec::new();
        prune_retained(
            &mut copies,
            |copy| copy.1,
            |copy| {
                tried.push(copy.0);
                !busy.contains(&copy.0)
            },
        );
        (tried, copies.into_iter().map(|copy| copy.0).collect())
    }

    #[test]
    fn the_newest_copies_are_kept() {
        let small = [(1, MIB), (2, MIB), (3, MIB)];
        assert_eq!(prune(&small, &[]), (vec![], vec![1, 2, 3]));
        let more = [(1, MIB), (2, MIB), (3, MIB), (4, MIB), (5, MIB)];
        assert_eq!(prune(&more, &[]), (vec![1, 2], vec![3, 4, 5]));
        assert_eq!(prune(&[], &[]), (vec![], vec![]));
    }

    #[test]
    fn the_oldest_go_while_the_rest_is_over_the_size_cap() {
        let videos = [(1, 900 * MIB), (2, 900 * MIB), (3, 900 * MIB)];
        assert_eq!(prune(&videos, &[]), (vec![1], vec![2, 3]));
        // A small copy behind a big one is removed with it, oldest first.
        let mixed = [(1, MIB), (2, 1500 * MIB), (3, 1000 * MIB)];
        assert_eq!(prune(&mixed, &[]), (vec![1, 2], vec![3]));
    }

    #[test]
    fn the_newest_copy_stays_whatever_its_size() {
        assert_eq!(prune(&[(1, 5 << 30)], &[]), (vec![], vec![1]));
        assert_eq!(prune(&[(1, MIB), (2, 5 << 30)], &[]), (vec![1], vec![2]));
    }

    #[test]
    fn a_copy_still_open_is_kept_and_tried_again() {
        let copies = [(1, MIB), (2, MIB), (3, MIB), (4, MIB), (5, MIB)];
        let (tried, left) = prune(&copies, &[1]);
        assert_eq!(tried, vec![1, 2]);
        assert_eq!(left, vec![1, 3, 4, 5]);
        let next: Vec<_> = left.iter().map(|&n| (n, MIB)).collect();
        assert_eq!(prune(&next, &[]), (vec![1], vec![3, 4, 5]));
    }

    #[test]
    fn a_removed_copy_is_gone_and_its_folder_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let staged = stage_entry(&archive, "docs/inner/report.txt").unwrap();
        let folder = staged.work.path().to_path_buf();
        assert_eq!(staged.len(), b"quarterly\n".len() as u64);
        assert!(staged.remove());
        drop(staged);
        assert!(!folder.exists());
    }

    #[test]
    fn the_open_archive_keeps_its_latest_copies_under_the_size_cap() {
        let len = |copy: &(u32, u64)| copy.1;
        let small: Vec<_> = (1..=32).map(|n| (n, MIB)).collect();
        assert_eq!(over_cap(&small, len, KEEP_OPEN), 0);
        let more: Vec<_> = (1..=35).map(|n| (n, MIB)).collect();
        assert_eq!(over_cap(&more, len, KEEP_OPEN), 3);
        let videos = [(1, 900 * MIB), (2, 900 * MIB), (3, 900 * MIB)];
        assert_eq!(over_cap(&videos, len, KEEP_OPEN), 1);
        assert_eq!(over_cap(&[(1, 5 << 30)], len, KEEP_OPEN), 0);
    }

    #[test]
    fn a_copy_just_sent_to_a_viewer_or_still_held_is_not_removed() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let staged = stage_entry(&archive, "docs/inner/report.txt").unwrap();
        let path = staged.path().to_path_buf();
        let at = Instant::now();
        let opened = Opened {
            copy: Arc::new(staged),
            at,
        };
        assert!(!opened.try_remove(at));
        assert!(!opened.try_remove(at + GRACE - Duration::from_secs(1)));
        let held = opened.copy.clone();
        assert!(!opened.try_remove(at + GRACE));
        assert!(path.exists());
        drop(held);
        assert!(opened.try_remove(at + GRACE));
        assert!(!path.exists());
    }

    /// The keys of `open`, least recently opened first.
    fn keys(open: &[(u32, Opened)]) -> Vec<u32> {
        open.iter().map(|(key, _)| *key).collect()
    }

    #[test]
    fn reopening_moves_a_copy_to_the_end_and_a_new_copy_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let copy = || Arc::new(stage_entry(&archive, "docs/inner/report.txt").unwrap());
        let now = Instant::now();
        let mut open = Vec::new();
        let first = copy();
        for (key, copy) in [(1, first.clone()), (2, copy()), (3, copy())] {
            assert!(keep_open(&mut open, key, copy, now).is_empty());
        }
        assert_eq!(keys(&open), [1, 2, 3]);
        // The same copy opened again is kept, now as the latest.
        let later = now + Duration::from_secs(5);
        assert!(keep_open(&mut open, 1, first.clone(), later).is_empty());
        assert_eq!(keys(&open), [2, 3, 1]);
        assert!(Arc::ptr_eq(&open[2].1.copy, &first));
        assert_eq!(open[2].1.at, later);
        // A new copy of the same entry sends the old one out.
        let replaced = open[0].1.copy.clone();
        let out = keep_open(&mut open, 2, copy(), later);
        assert_eq!(out.len(), 1);
        assert!(Arc::ptr_eq(&out[0].copy, &replaced));
        assert_eq!(keys(&open), [3, 1, 2]);
    }

    #[test]
    fn copies_over_the_open_cap_leave_only_after_the_grace() {
        let dir = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path());
        let copy = || Arc::new(stage_entry(&archive, "docs/inner/report.txt").unwrap());
        let start = Instant::now();
        let mut open = Vec::new();
        for key in 0..=KEEP_OPEN as u32 {
            assert!(keep_open(&mut open, key, copy(), start).is_empty());
        }
        assert_eq!(open.len(), KEEP_OPEN + 1, "a young copy stays over the cap");
        let soon = start + OPEN_GRACE - Duration::from_secs(1);
        assert!(keep_open(&mut open, 100, copy(), soon).is_empty());
        let out = keep_open(&mut open, 101, copy(), start + OPEN_GRACE);
        assert_eq!(out.len(), 3);
        assert_eq!(open.len(), KEEP_OPEN);
        assert_eq!(keys(&open)[..2], [3, 4]);
        assert_eq!(keys(&open)[KEEP_OPEN - 2..], [100, 101]);
    }
}
