//! Merge files keep their file number when a part is renamed to its final
//! name. Record it before exposing a part, separately from the commit that
//! says its data is durable. A matching checksum alone never grants ownership.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::archive::Item;
use crate::engine::{Job, Run, part_path};
use crate::platform;

pub(crate) type Files = BTreeMap<PathBuf, Created>;
pub(crate) type Staging = BTreeMap<PathBuf, [u8; 16]>;

pub(crate) fn reserve(path: &Path) -> Result<[u8; 16]> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("choosing a temporary name: {e}"))?;
    let stage = stage_path(path, nonce);
    if fs::symlink_metadata(&stage).is_ok() {
        bail!(
            "{} already exists. Resume extraction to choose another name",
            stage.display()
        );
    }
    Ok(nonce)
}

pub(crate) fn stage_path(dest: &Path, nonce: [u8; 16]) -> PathBuf {
    dest.with_file_name(format!(".hatchzip-{:032x}", u128::from_le_bytes(nonce)))
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Created {
    volume: u64,
    file: u64,
    size: u64,
    checkpoint: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mtime: Option<(i64, u32)>,
}

impl Created {
    pub(crate) fn new(id: platform::Identity, size: u64) -> Self {
        Self {
            volume: id.volume,
            file: id.file,
            size,
            checkpoint: 0,
            mtime: None,
        }
    }

    pub(crate) fn finished(id: platform::Identity) -> Self {
        Self {
            checkpoint: id.size,
            mtime: Some(id.mtime),
            ..Self::new(id, id.size)
        }
    }

    pub(crate) fn check_finished(mut self, path: &Path) -> Result<()> {
        // Early version 22 journals recorded a zero checkpoint even for a
        // finished target. A partial file can never serve as a link target.
        self.checkpoint = self.size;
        let id = self.at(path)?;
        if self.mtime.is_some_and(|mtime| mtime != id.mtime) {
            bail!(
                "{} changed since extraction. Restore the extracted file before resuming",
                path.display()
            );
        }
        Ok(())
    }

    pub(crate) fn complete(self, id: &platform::Identity) -> bool {
        (self.volume, self.file, self.size) == (id.volume, id.file, id.size)
    }

    pub fn check(self, path: &Path, id: &platform::Identity) -> Result<()> {
        if (self.volume, self.file) != (id.volume, id.file)
            || !(self.checkpoint..=self.size).contains(&id.size)
        {
            bail!(
                "{} is not the file this extraction recorded. Leave the original in place and move the other file away before resuming",
                path.display()
            );
        }
        Ok(())
    }

    pub fn at(self, path: &Path) -> Result<platform::Identity> {
        let id = platform::path_identity(path)
            .with_context(|| format!("checking {}", path.display()))?;
        self.check(path, &id)?;
        Ok(id)
    }

    /// On FAT a rename or the first allocation can change the file number.
    /// Only the original handle held across that operation can supply the
    /// new number. Never infer it from the path on a later run.
    pub(crate) fn after_copy_step(self, file: &File, path: &Path) -> Result<Option<Self>> {
        let id = platform::file_identity(file)
            .with_context(|| format!("checking the copied file {}", path.display()))?;
        let updated = Self {
            file: id.file,
            ..self
        };
        updated.check(path, &id)?;
        updated.at(path)?;
        Ok((self.file != id.file).then_some(updated))
    }

    pub fn open(self, path: &Path) -> Result<File> {
        let file = platform::open_existing_no_follow(path)
            .with_context(|| format!("opening {}", path.display()))?;
        let id = platform::file_identity(&file)?;
        self.check(path, &id)?;
        if id.size != 0 {
            bail!(
                "{} changed before writing started. Move it away and resume extraction",
                path.display()
            );
        }
        Ok(file)
    }
}

impl Job {
    pub(crate) fn created(&self, rel: &Path) -> Result<Option<Created>> {
        if !self.merging {
            return Ok(None);
        }
        let Some(record) = self.owned.get(rel) else {
            bail!(
                "{} was not recorded by this extraction. Move it away and resume extraction",
                rel.display()
            );
        };
        Ok(Some(*record))
    }

    pub(crate) fn check_created(&self, item: &Item, path: &Path) -> Result<()> {
        if let Some(record) = self.created(&item.path)?
            && record.at(path)?.size != item.size
        {
            bail!(
                "{} changed size. Check the file before resuming extraction",
                path.display()
            );
        }
        Ok(())
    }
}

impl Run<'_> {
    /// Reserve the batch names before creating them. A kill as soon as a part name
    /// appears must already leave enough information to recognise it.
    pub(crate) fn prepare_merge(
        &mut self,
        files: impl Iterator<Item = (PathBuf, u64)>,
    ) -> Result<()> {
        let mut staged = Vec::new();
        for (rel, size) in files {
            let part = part_path(&self.journal.output.join(&rel));
            let parent = part.parent().context("missing output folder")?;
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
            let nonce = reserve(&part)?;
            let stage = stage_path(&part, nonce);
            self.journal.staging.insert(rel.clone(), nonce);
            self.journal.owned.remove(&rel);
            staged.push((rel, size, stage, part));
        }
        if staged.is_empty() {
            return Ok(());
        }
        self.journal.save(&self.paths)?;
        for (rel, size, stage, _) in &staged {
            let file = platform::create_new_no_follow(stage)
                .with_context(|| format!("creating {}", stage.display()))?;
            let id = platform::file_identity(&file)?;
            let record = Created::new(id, *size);
            self.job.owned.insert(rel.clone(), record);
            self.journal.owned.insert(rel.clone(), record);
            crate::engine::crash_point("merge-creating");
        }
        self.journal.save(&self.paths)?;
        crate::engine::crash_point("merge-staged");
        for (rel, _, stage, part) in staged {
            self.journal.owned[&rel].at(&stage)?;
            platform::rename_no_replace(&stage, &part).with_context(|| {
                format!(
                    "creating {}. Move any existing file away and resume extraction",
                    part.display()
                )
            })?;
        }
        self.journal.staging.clear();
        Ok(())
    }

    pub(crate) fn checkpoint_merge(
        &mut self,
        rel: &Path,
        part: &Path,
        file: &File,
        written: u64,
    ) -> Result<()> {
        if let Some(record) = self.job.created(rel)? {
            record.check(part, &platform::file_identity(file)?)?;
            if record.at(part)?.size != written {
                bail!(
                    "{} changed size before saving progress. Check the file before resuming extraction",
                    part.display()
                );
            }
            self.journal
                .owned
                .get_mut(rel)
                .context("missing merge record")?
                .checkpoint = written;
        }
        Ok(())
    }
}

impl Job {
    /// Only an entry of this archive can supply the parent. Never walk the
    /// destination looking for files whose names happen to look temporary.
    pub(crate) fn clear_staging(&self, out: &Path) -> Result<()> {
        if self.staging.is_empty() {
            return Ok(());
        }
        for item in self.units.iter().flat_map(|u| &u.items) {
            let Some(&nonce) = self.staging.get(&item.path) else {
                continue;
            };
            let rel = stage_path(&item.path, nonce);
            let path = out.join(&rel);
            let meta = match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                result => result.with_context(|| format!("checking {}", path.display()))?,
            };
            let id = platform::meta_identity(&path, &meta)?;
            // Until the creation records are saved only the reserved,
            // unguessable name exists. No writer opens it under that name.
            if let Some(record) = self.owned.get(&item.path) {
                record.check(&path, &id)?;
            }
            if !meta.is_file()
                || id.size != 0
                || platform::names(&path, &meta)? != 1
                || !crate::session::removed_if_same(out, &rel, &id)?
            {
                bail!(
                    "{} changed. Move it away and resume extraction",
                    path.display()
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renamed_copy_takes_its_new_number_only_from_the_open_file() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join("stage");
        let part = dir.path().join("part");
        let file = platform::create_new_no_follow(&stage).unwrap();
        platform::rename_no_replace(&stage, &part).unwrap();
        // Simulate a drive that assigned a different number to the stage.
        let mut before = platform::file_identity(&file).unwrap();
        before.file ^= 1;
        let old = Created::new(before, 10);
        assert!(old.at(&part).is_err());
        let new = old.after_copy_step(&file, &part).unwrap().unwrap();
        new.at(&part).unwrap();
        assert!(new.after_copy_step(&file, &part).unwrap().is_none());

        // A different empty file at the new name is never adopted.
        platform::rename_no_replace(&part, &stage).unwrap();
        fs::write(&part, []).unwrap();
        assert!(old.after_copy_step(&file, &part).is_err());
    }
}
