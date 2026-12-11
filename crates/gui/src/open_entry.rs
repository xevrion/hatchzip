//! Stage a single regular document or media file without changing the archive.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use tempfile::TempDir;

use crate::{drag, platform};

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
                    | "rtf"
                    | "doc"
                    | "docx"
                    | "xls"
                    | "xlsx"
                    | "ppt"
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
                matches!(part, Component::Normal(name) if !name.to_string_lossy().contains(':'))
            })
        {
            return None;
        }
        Some(Self(entry))
    }
}

// A default-app launcher may just forward the file to an existing window.
// Keep the copy until HatchZip closes, not until the launcher returns.
pub(crate) struct Staged {
    work: TempDir,
    entry: PathBuf,
}

pub(crate) fn stage(source: &drag::Source, plan: &Plan) -> Result<Staged> {
    let work =
        platform::new_preview_dir().context("creating a temporary folder for the preview")?;
    let output = drag::extract_one(source, &plan.0, work.path())?;
    let entry = output.join(&plan.0);
    let meta = entry
        .symlink_metadata()
        .context("checking the preview file")?;
    if !meta.is_file() || !inside(&entry, work.path()) {
        bail!("the preview is not a regular file in the temporary folder");
    }
    platform::copy_download_mark(&source.archive, &entry)?;
    platform::mark_preview_readonly(&entry).context("making the temporary copy read-only")?;
    Ok(Staged { work, entry })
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
        ] {
            assert!(Plan::for_entry(path.into()).is_none());
        }
    }
}
