//! Stages an archive program without changing its archive. The platform
//! launch is deliberately separate from choosing and extracting the files.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use tempfile::TempDir;

use crate::drag;
use crate::zip_edit::{self, Fingerprint};

pub(crate) struct Plan {
    pub(crate) entry: PathBuf,
    pub(crate) folder: Option<PathBuf>,
    pub(crate) kind: FileType,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileType {
    Document,
    Executable,
    Installer,
}

impl FileType {
    pub(crate) fn of(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        Some(match ext.as_str() {
            "exe" => Self::Executable,
            "msi" => Self::Installer,
            "txt" | "md" | "log" | "csv" | "pdf" | "rtf" | "doc" | "docx" | "xls" | "xlsx"
            | "ppt" | "pptx" | "odt" | "ods" | "odp" | "epub" | "jpg" | "jpeg" | "png" | "gif"
            | "webp" | "bmp" | "avif" | "tif" | "tiff" | "heic" | "mp3" | "wav" | "flac"
            | "m4a" | "aac" | "ogg" | "opus" | "mp4" | "mkv" | "mov" | "avi" | "webm" | "mpeg"
            | "mpg" => Self::Document,
            _ => return None,
        })
    }

    pub(crate) fn is_supported(self) -> bool {
        self == Self::Document || crate::platform::RUN_ARCHIVE_PROGRAMS
    }
}

impl Plan {
    pub(crate) fn for_entry(entry: PathBuf) -> Option<Self> {
        let kind = FileType::of(&entry)?;
        let mut parts = entry.components();
        let Component::Normal(first) = parts.next()? else {
            return None;
        };
        let folder = (kind != FileType::Document && !parts.as_path().as_os_str().is_empty())
            .then(|| PathBuf::from(first));
        if !parts.all(|component| matches!(component, Component::Normal(_))) {
            return None;
        }
        Some(Self {
            entry,
            folder,
            kind,
        })
    }
}

/// The shell does not always give us a process to wait for. Keep the files
/// if we cannot tell that the launched process has stopped.
#[allow(dead_code)] // Only Windows offers the launch action.
pub(crate) enum Launch {
    Exited,
    Untracked,
}

pub(crate) struct Staged {
    work: TempDir,
    archive: PathBuf,
    entry: PathBuf,
    kind: FileType,
    edit: Option<(zip_edit::Original, Fingerprint)>,
}

pub(crate) fn stage(source: &drag::Source, plan: &Plan) -> Result<Staged> {
    let original = if plan.kind == FileType::Document && source.password.is_none() {
        zip_edit::Original::read(&source.archive, &plan.entry).ok()
    } else {
        None
    };
    let work = tempfile::Builder::new()
        .prefix("hatchzip-run-")
        .tempdir()
        .context("creating a temporary folder for the program")?;
    let only = if plan.kind == FileType::Document {
        Some(std::slice::from_ref(&plan.entry))
    } else {
        plan.folder.as_ref().map(std::slice::from_ref)
    };
    let output = drag::extract_temporary(source, only, work.path())?;
    let entry = output.join(&plan.entry);
    let meta = entry
        .symlink_metadata()
        .with_context(|| format!("checking {}", entry.display()))?;
    if !meta.is_file() || !entry.canonicalize()?.starts_with(output.canonicalize()?) {
        bail!("the selected entry is not a regular file inside the temporary folder");
    }
    Ok(Staged {
        edit: original.and_then(|original| {
            zip_edit::fingerprint(&entry)
                .ok()
                .map(|before| (original, before))
        }),
        work,
        archive: source.archive.clone(),
        entry,
        kind: plan.kind,
    })
}

impl Staged {
    pub(crate) fn can_update(&self) -> bool {
        self.edit.is_some()
    }

    pub(crate) fn open_args(&self) -> (PathBuf, PathBuf, FileType) {
        (self.archive.clone(), self.entry.clone(), self.kind)
    }

    pub(crate) fn edit_baseline(&self) -> Option<(PathBuf, Fingerprint)> {
        self.edit
            .as_ref()
            .map(|(_, before)| (self.entry.clone(), *before))
    }

    pub(crate) fn save(&self, edited: Fingerprint) -> Result<()> {
        let (original, _) = self
            .edit
            .as_ref()
            .context("this archive cannot be updated")?;
        if !self.entry.symlink_metadata()?.is_file()
            || !self
                .entry
                .canonicalize()?
                .starts_with(self.work.path().canonicalize()?)
        {
            bail!("the edited copy is no longer a regular file in the temporary folder");
        }
        original.replace(&self.entry, edited)
    }

    pub(crate) fn keep(self) -> PathBuf {
        self.work.keep()
    }

    pub(crate) fn cleanup(self) -> Option<PathBuf> {
        let path = self.work.path().to_path_buf();
        self.work.close().err().map(|_| path)
    }

    /// Remove only the directory created for this run, and never while the
    /// shell process we are waiting on is live.
    pub(crate) fn launch(
        self,
        start: impl FnOnce(&Path, &Path, FileType) -> Result<Launch>,
    ) -> Result<Option<PathBuf>> {
        match start(&self.archive, &self.entry, self.kind)? {
            Launch::Exited if self.kind == FileType::Executable => Ok(self.cleanup()),
            Launch::Exited | Launch::Untracked => Ok(Some(self.keep())),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;

    use super::*;

    #[test]
    fn selects_the_top_level_folder_or_the_whole_archive() {
        assert_eq!(
            Plan::for_entry("App/bin/demo.EXE".into()).unwrap().folder,
            Some("App".into())
        );
        assert!(Plan::for_entry("demo.exe".into()).unwrap().folder.is_none());
        assert_eq!(
            FileType::of(Path::new("setup.MSI")),
            Some(FileType::Installer)
        );
        assert_eq!(
            FileType::of(Path::new("photo.PNG")),
            Some(FileType::Document)
        );
        for other in [
            "../demo.exe",
            "/demo.exe",
            "App/../demo.exe",
            "demo.lnk",
            "cmd.bat",
        ] {
            assert!(Plan::for_entry(other.into()).is_none());
        }
    }

    #[test]
    fn stages_the_program_and_dependencies_then_cleans_up_without_changing_the_zip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("program.zip");
        let mut zip = zip::ZipWriter::new(fs::File::create(&archive)?);
        let options = zip::write::SimpleFileOptions::default();
        for (name, bytes) in [
            ("App/bin/demo.exe", b"fake executable bytes".as_slice()),
            ("App/lib/library.dll", b"library bytes"),
            ("outside.txt", b"outside bytes"),
            ("App/manual.pdf", b"document bytes"),
            ("standalone.exe", b"root executable"),
        ] {
            zip.start_file(name, options)?;
            zip.write_all(bytes)?;
        }
        zip.finish()?;
        let before = fs::read(&archive)?;
        let source = drag::Source {
            archive: archive.clone(),
            password: None,
            keep_free: 0,
        };
        let staged = stage(
            &source,
            &Plan::for_entry("App/bin/demo.exe".into()).unwrap(),
        )?;
        let path = staged.work.path().to_path_buf();
        assert!(
            staged
                .launch(|origin, program, kind| {
                    assert_eq!(origin, archive);
                    assert_eq!(kind, FileType::Executable);
                    assert_eq!(fs::read(program)?, b"fake executable bytes");
                    assert_eq!(
                        fs::read(path.join("out/App/lib/library.dll"))?,
                        b"library bytes"
                    );
                    assert!(!path.join("out/outside.txt").exists());
                    Ok(Launch::Exited)
                })?
                .is_none()
        );
        assert!(!path.exists());
        assert_eq!(fs::read(&archive)?, before);

        let staged = stage(&source, &Plan::for_entry("standalone.exe".into()).unwrap())?;
        let saved = staged
            .launch(|_, program, _| {
                assert_eq!(fs::read(program)?, b"root executable");
                Ok(Launch::Untracked)
            })?
            .unwrap();
        assert_eq!(fs::read(saved.join("out/outside.txt"))?, b"outside bytes");
        fs::remove_dir_all(saved)?;
        assert_eq!(fs::read(&archive)?, before);

        let staged = stage(&source, &Plan::for_entry("App/manual.pdf".into()).unwrap())?;
        let saved = staged
            .launch(|_, file, kind| {
                assert_eq!(kind, FileType::Document);
                assert_eq!(fs::read(file)?, b"document bytes");
                assert!(!file.with_file_name("bin").exists());
                Ok(Launch::Untracked)
            })?
            .unwrap();
        fs::remove_dir_all(saved)?;
        assert_eq!(fs::read(&archive)?, before);
        Ok(())
    }
}
