//! Stage a single regular document or media file without changing the archive.

use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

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
}

pub(crate) fn stage(source: &drag::Source, plan: &Plan, stop: &AtomicBool) -> Result<Staged> {
    let work =
        platform::new_preview_dir().context("creating a temporary folder for the preview")?;
    let lock = lock_preview(work.path()).context("locking the temporary preview folder")?;
    let output = drag::extract_one(source, &plan.0, work.path(), stop)?;
    if stop.load(Ordering::Acquire) {
        bail!("the temporary extraction stopped");
    }
    let entry = output.join(&plan.0);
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
}

impl Drop for Staged {
    fn drop(&mut self) {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
