//! The journal of a pack that removes its sources, `<archive>.hatchzip-pack`.
//!
//! It lists every entry the archive holds up to `committed_len`, which is
//! all a resume needs: the central directory is written from it at the end,
//! and whatever a crash left past `committed_len` is cut off. It is replaced
//! atomically, as the extraction journal is, and it is a different file
//! under a different name, so no build takes one for the other.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use super::Method;
use super::writer::LOCAL_FIXED;
use crate::platform::Identity;
use crate::{fsutil, platform};

const KIND: &str = "hatchzip-pack";
const VERSION: u32 = 1;

fn is_false(b: &bool) -> bool {
    !*b
}

/// A file or link whose bytes are in the archive below `committed_len`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Entry {
    /// The path in the archive, `/` between components.
    pub name: String,
    /// A symbolic link, its target the entry's data.
    #[serde(default, skip_serializing_if = "is_false")]
    pub link: bool,
    /// Where its local header starts.
    pub offset: u64,
    pub method: u16,
    pub compressed: u64,
    pub size: u64,
    pub crc: u32,
    pub mode: u32,
    /// Whole seconds from 1970, which is all a ZIP keeps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<i64>,
    /// The local header carries ZIP64 sizes.
    #[serde(default, skip_serializing_if = "is_false")]
    pub zip64: bool,
    /// The source as it was when it was read. A record only: a resume
    /// compares bytes, never this.
    pub source: Identity,
}

/// A folder as it was before the run removed anything from it. Its entry is
/// written at the end, since removing files changes a folder's time.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(super) struct Folder {
    pub name: String,
    pub mode: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<i64>,
}

/// A committed entry whose source was left in the folder, and why.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Kept {
    pub name: String,
    pub why: String,
    /// When it was last compared, the source held exactly the entry's
    /// bytes, and it stayed for another reason, such as a second hard link.
    #[serde(default, skip_serializing_if = "is_false")]
    pub same: bool,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Journal {
    kind: String,
    version: u32,
    /// The folder being packed, canonical.
    pub source: PathBuf,
    /// The archive's name once it is complete.
    pub archive: PathBuf,
    method: String,
    level: u32,
    /// Every ZIP64 field is written, for the tests.
    #[serde(default, skip_serializing_if = "is_false")]
    pub zip64: bool,
    /// The archive's length after the last commit. Everything past it is an
    /// uncommitted batch, whose sources were never touched.
    pub committed_len: u64,
    pub entries: Vec<Entry>,
    pub folders: Vec<Folder>,
    #[serde(default)]
    pub kept: Vec<Kept>,
    /// The folder entries and the central directory are written and
    /// flushed, and the archive is `final_len` bytes. Only its name, the
    /// emptied folders and this journal are left.
    #[serde(default, skip_serializing_if = "is_false")]
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_len: Option<u64>,
    /// `pack --restore` was started: the run only ends by putting the files
    /// back, never by packing more.
    #[serde(default, skip_serializing_if = "is_false")]
    pub restoring: bool,
}

pub(super) fn secs(t: Option<SystemTime>) -> Option<i64> {
    t.and_then(fsutil::epoch_secs)
}

pub(super) fn time(secs: Option<i64>) -> Option<SystemTime> {
    secs.and_then(fsutil::from_epoch_secs)
}

/// Whether `name` is a path a journal may name: components below the source
/// folder and nothing else, as the walk writes them.
fn inside(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', ':', '\0'])
        && name
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

impl Journal {
    pub fn new(
        source: &Path,
        archive: &Path,
        method: Method,
        zip64: bool,
        folders: Vec<Folder>,
    ) -> Self {
        let (method, level) = match method {
            Method::Store => ("store", 0),
            Method::Deflate(level) => ("deflate", level),
        };
        Self {
            kind: KIND.into(),
            version: VERSION,
            source: source.to_path_buf(),
            archive: archive.to_path_buf(),
            method: method.into(),
            level,
            zip64,
            committed_len: 0,
            entries: Vec::new(),
            folders,
            kept: Vec::new(),
            done: false,
            final_len: None,
            restoring: false,
        }
    }

    /// The method the run started with, which a resume goes on with.
    pub fn method(&self) -> Method {
        match self.method.as_str() {
            "store" => Method::Store,
            _ => Method::Deflate(self.level),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec(self)?;
        fsutil::write_atomic(path, &bytes).with_context(|| format!("saving {}", path.display()))
    }

    /// Reads a journal, never through a link, and refuses one that does not
    /// describe an archive pack wrote. Whether this computer started the
    /// pack is the caller's to check.
    pub fn load(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        platform::open_read_no_follow(path)
            .and_then(|mut f| f.read_to_end(&mut bytes))
            .with_context(|| format!("reading {}", path.display()))?;
        let unreadable = || {
            anyhow!(
                "{} is not a journal of a pack this version can read. Nothing was modified",
                path.display()
            )
        };
        let head: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| unreadable())?;
        if head["kind"] != KIND {
            return Err(unreadable());
        }
        if head["version"].as_u64().is_none_or(|v| v > VERSION.into()) {
            bail!(
                "{} was written by a newer version of HatchZip. Update HatchZip to go on with \
                 this pack. Nothing was modified",
                path.display()
            );
        }
        let journal: Self = serde_json::from_slice(&bytes).map_err(|_| unreadable())?;
        journal.check().map_err(|why| {
            anyhow!(
                "{} does not describe an archive pack wrote ({why}). Nothing was modified",
                path.display()
            )
        })?;
        Ok(journal)
    }

    fn check(&self) -> Result<(), String> {
        if !matches!(
            (self.method.as_str(), self.level),
            ("store", 0) | ("deflate", 1..=9)
        ) {
            return Err("an unknown method".into());
        }
        let mut names = HashSet::new();
        let mut end = 0u64;
        for e in &self.entries {
            if !inside(&e.name) {
                return Err(format!("the name '{}'", e.name));
            }
            if !names.insert(e.name.as_str()) {
                return Err(format!("'{}' listed twice", e.name));
            }
            if e.offset < end {
                return Err(format!("'{}' overlaps the entry before it", e.name));
            }
            end = e
                .offset
                .checked_add(LOCAL_FIXED + e.name.len() as u64)
                .and_then(|n| n.checked_add(e.compressed))
                .ok_or_else(|| format!("the size of '{}'", e.name))?;
        }
        if end > self.committed_len {
            return Err("entries past the committed length".into());
        }
        if let Some(f) = self.folders.iter().find(|f| !inside(&f.name)) {
            return Err(format!("the folder name '{}'", f.name));
        }
        if let Some(k) = self.kept.iter().find(|k| !names.contains(k.name.as_str())) {
            return Err(format!("'{}' kept but not packed", k.name));
        }
        match (self.done, self.final_len) {
            (true, Some(len)) if len >= self.committed_len => Ok(()),
            (false, None) => Ok(()),
            _ => Err("a final length that does not fit".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, offset: u64, compressed: u64) -> Entry {
        Entry {
            name: name.into(),
            link: false,
            offset,
            method: 0,
            compressed,
            size: compressed,
            crc: 0,
            mode: 0o100644,
            mtime: Some(1_700_000_000),
            zip64: false,
            source: Identity {
                size: compressed,
                mtime: (0, 0),
                ctime: (0, 0),
                file: 1,
                volume: 1,
            },
        }
    }

    fn journal() -> Journal {
        let mut j = Journal::new(
            Path::new("/data/site"),
            Path::new("/data/site.zip"),
            Method::Deflate(6),
            false,
            vec![Folder {
                name: "docs".into(),
                mode: 0o40755,
                mtime: None,
            }],
        );
        j.entries.push(entry("a.txt", 0, 10));
        j.entries.push(entry("docs/b.txt", 100, 20));
        j.committed_len = 200;
        j
    }

    #[test]
    fn a_journal_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site.zip.hatchzip-pack");
        let j = journal();
        j.save(&path).unwrap();
        let back = Journal::load(&path).unwrap();
        assert_eq!(back.entries.len(), 2);
        assert_eq!(back.committed_len, 200);
        assert_eq!(back.method(), Method::Deflate(6));
        assert_eq!(back.folders, j.folders);
    }

    /// A journal can only name paths below the folder, entries that do not
    /// overlap, and nothing past the committed length.
    #[test]
    fn journals_that_describe_no_pack_are_refused() {
        type Change = Box<dyn Fn(&mut Journal)>;
        let cases: Vec<(&str, Change)> = vec![
            ("the name", Box::new(|j| j.entries[0].name = "../a".into())),
            (
                "the name",
                Box::new(|j| j.entries[0].name = "/etc/passwd".into()),
            ),
            ("the name", Box::new(|j| j.entries[0].name = "a//b".into())),
            ("the name", Box::new(|j| j.entries[0].name = "C:\\x".into())),
            (
                "listed twice",
                Box::new(|j| j.entries[1].name = "a.txt".into()),
            ),
            ("overlaps", Box::new(|j| j.entries[1].offset = 20)),
            ("past the committed", Box::new(|j| j.committed_len = 120)),
            (
                "the folder name",
                Box::new(|j| j.folders[0].name = "..".into()),
            ),
            (
                "kept but not packed",
                Box::new(|j| {
                    j.kept.push(Kept {
                        name: "c.txt".into(),
                        why: String::new(),
                        same: false,
                    })
                }),
            ),
            ("final length", Box::new(|j| j.done = true)),
            ("unknown method", Box::new(|j| j.level = 12)),
        ];
        for (says, change) in cases {
            let mut j = journal();
            change(&mut j);
            let why = j.check().unwrap_err();
            assert!(why.contains(says), "expected '{says}' in '{why}'");
        }
        assert!(journal().check().is_ok());
    }

    /// Extraction's journal and anything from a newer build are not read.
    #[test]
    fn other_journals_are_not_taken_for_this_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.zip.hatchzip-pack");
        std::fs::write(&path, br#"{"version":3,"format":"zip","committed_len":0}"#).unwrap();
        let e = Journal::load(&path).err().unwrap();
        assert!(format!("{e:#}").contains("not a journal of a pack"));

        let mut newer = serde_json::to_value(journal()).unwrap();
        newer["version"] = 2.into();
        std::fs::write(&path, serde_json::to_vec(&newer).unwrap()).unwrap();
        let e = Journal::load(&path).err().unwrap();
        assert!(format!("{e:#}").contains("newer version"));
    }
}
