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

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Created {
    volume: u64,
    file: u64,
    size: u64,
    checkpoint: u64,
}

impl Created {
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
    /// One journal write for the batch. A kill as soon as a part name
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
            let mut nonce = [0; 16];
            getrandom::fill(&mut nonce)
                .map_err(|e| anyhow::anyhow!("choosing a temporary name: {e}"))?;
            let stage = parent.join(format!(".hatchzip-{:032x}", u128::from_le_bytes(nonce)));
            let file = platform::create_new_no_follow(&stage)
                .with_context(|| format!("creating {}", stage.display()))?;
            let id = platform::file_identity(&file)?;
            let record = Created {
                volume: id.volume,
                file: id.file,
                size,
                checkpoint: 0,
            };
            self.job.owned.insert(rel.clone(), record);
            self.journal.owned.insert(rel, record);
            staged.push((stage, part, record));
        }
        if !staged.is_empty() {
            self.journal.save(&self.paths)?;
            for (stage, part, record) in staged {
                record.at(&stage)?;
                platform::rename_no_replace(&stage, &part).with_context(|| {
                    format!(
                        "creating {}. Move any existing file away and resume extraction",
                        part.display()
                    )
                })?;
            }
        }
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
