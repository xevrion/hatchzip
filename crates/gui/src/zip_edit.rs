//! Replaces one edited file in an ordinary ZIP. The original stays in place
//! until the replacement ZIP has been written, reopened and verified.

use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use zip::{CompressionMethod, ZipArchive, ZipWriter};

pub(crate) type Fingerprint = [u8; 32];

pub(crate) fn fingerprint(path: &Path) -> Result<Fingerprint> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    hash(&mut file)
}

fn hash(reader: &mut impl Read) -> Result<Fingerprint> {
    let mut digest = Sha256::new();
    let mut buf = [0; 64 * 1024];
    loop {
        let read = reader.read(&mut buf)?;
        if read == 0 {
            return Ok(digest.finalize().into());
        }
        digest.update(&buf[..read]);
    }
}

pub(crate) struct Original {
    archive: PathBuf,
    name: String,
    fingerprint: Fingerprint,
}

impl Original {
    pub(crate) fn read(archive: &Path, entry: &Path) -> Result<Self> {
        if !archive
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
            || hatchzip_core::archive::storage::is_split_zip(archive)
            || !archive.symlink_metadata()?.is_file()
            || archive.metadata()?.permissions().readonly()
        {
            bail!("only an ordinary ZIP can be updated");
        }
        let archive = archive.canonicalize()?;
        let name = entry
            .to_str()
            .context("reading the entry name")?
            .replace('\\', "/");
        let mut file = File::open(&archive)?;
        let mut signature = [0; 4];
        file.read_exact(&mut signature)?;
        if signature != *b"PK\x03\x04" {
            bail!("only a ZIP without a prefix can be updated");
        }
        file.rewind()?;
        let mut zip = ZipArchive::new(&mut file)?;
        if zip.offset() != 0
            || zip.has_duplicate_names()
            || zip
                .raw_zip64_extensible_data_sector()
                .is_some_and(|data| !data.is_empty())
        {
            bail!("this ZIP cannot be updated without losing information");
        }
        for i in 0..zip.len() {
            if zip.by_index_raw(i)?.encrypted() {
                bail!("an encrypted ZIP cannot be updated");
            }
        }
        let entry = zip.by_name(&name)?;
        if !entry.is_file() || entry.is_symlink() || entry.name_raw() != name.as_bytes() {
            bail!("the selected file cannot be updated in this ZIP");
        }
        drop(entry);
        drop(zip);
        file.rewind()?;
        let fingerprint = hash(&mut file)?;
        Ok(Self {
            archive,
            name,
            fingerprint,
        })
    }

    pub(crate) fn replace(&self, edited: &Path, expected: Fingerprint) -> Result<()> {
        let (_, progress) = hatchzip_core::session::locate(&self.archive)?;
        if progress.any_exist() {
            bail!("the archive is being extracted and was not updated");
        }
        if fingerprint(&self.archive)? != self.fingerprint {
            bail!("the archive changed while the file was open and was not updated");
        }
        let mut zip = ZipArchive::new(File::open(&self.archive)?)?;
        let count = zip.len();
        let mut candidate = tempfile::NamedTempFile::new_in(
            self.archive
                .parent()
                .context("finding the archive's folder")?,
        )
        .context("creating a replacement ZIP beside the original")?;
        {
            let mut writer = ZipWriter::new(candidate.as_file_mut());
            writer.set_raw_comment(zip.comment().into())?;
            let mut replaced = false;
            for i in 0..count {
                let entry = zip.by_index_raw(i)?;
                if entry.name_raw() == self.name.as_bytes() {
                    let mut file = File::open(edited)?;
                    let options = entry
                        .options()
                        .compression_method(CompressionMethod::Deflated)
                        .large_file(file.metadata()?.len() >= u32::MAX as u64)
                        .into_full_options()
                        .with_file_comment(entry.comment());
                    writer.start_file(&self.name, options)?;
                    io::copy(&mut file, &mut writer)?;
                    replaced = true;
                } else {
                    writer.raw_copy_file(entry)?;
                }
            }
            if !replaced {
                bail!("the selected entry is no longer in the ZIP");
            }
            writer.finish()?;
        }
        drop(zip);
        candidate.as_file_mut().rewind()?;
        let mut verified = ZipArchive::new(candidate.as_file_mut())?;
        if verified.len() != count || hash(&mut verified.by_name(&self.name)?)? != expected {
            bail!("the replacement ZIP did not match the edited file and was not published");
        }
        drop(verified);
        let perms = self.archive.metadata()?.permissions();
        if fingerprint(edited)? != expected {
            bail!("the edited file changed again while saving, so the ZIP was not updated");
        }
        if progress.any_exist()
            || !self.archive.symlink_metadata()?.is_file()
            || fingerprint(&self.archive)? != self.fingerprint
        {
            bail!("the original ZIP changed while the update was being prepared");
        }
        crate::platform::mark_replacement(&self.archive, candidate.path())?;
        candidate.as_file().set_permissions(perms)?;
        candidate.as_file().sync_all()?;
        candidate
            .persist(&self.archive)
            .map_err(|error| error.error)
            .with_context(|| format!("replacing {}", self.archive.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Cursor, Write};

    fn fixture(archive: &Path) -> Result<()> {
        let mut zip = ZipWriter::new(File::create(archive)?);
        zip.set_comment("Example")?;
        for (name, data) in [("dir/notes.txt", "original"), ("unchanged.md", "unchanged")] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())?;
            zip.write_all(data.as_bytes())?;
        }
        zip.finish()?;
        Ok(())
    }

    #[test]
    fn updates_one_entry_and_refuses_a_stale_edit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("example.zip");
        let edited = dir.path().join("notes.txt");
        fixture(&archive)?;
        let original = Original::read(&archive, Path::new("dir/notes.txt"))?;
        fs::write(&edited, b"edited notes")?;
        let expected = fingerprint(&edited)?;
        let before = fs::read(&archive)?;
        assert!(original.replace(&edited, [0; 32]).is_err());
        assert_eq!(fs::read(&archive)?, before);
        original.replace(&edited, expected)?;
        let updated = fs::read(&archive)?;
        assert!(original.replace(&edited, expected).is_err());
        assert_eq!(fs::read(&archive)?, updated);
        let mut zip = ZipArchive::new(Cursor::new(&updated))?;
        assert_eq!(zip.comment(), b"Example");
        assert_eq!(zip.len(), 2);
        let mut text = String::new();
        zip.by_name("dir/notes.txt")?.read_to_string(&mut text)?;
        assert_eq!(text, "edited notes");
        text.clear();
        zip.by_name("unchanged.md")?.read_to_string(&mut text)?;
        assert_eq!(text, "unchanged");
        assert_eq!(fs::read(&edited)?, b"edited notes");
        Ok(())
    }
}
