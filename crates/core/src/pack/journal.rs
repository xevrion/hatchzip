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

/// The packed folder's own permissions and time, which no entry of the
/// archive can hold: its entries are named from inside that folder.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Own {
    pub mode: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<i64>,
}

/// Which folder a path names, whatever it is called: the file and the
/// volume, never the times, which change as files leave it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FolderId {
    pub file: u64,
    pub volume: u64,
}

impl FolderId {
    /// The folder `path` names now, through every link on the way to it
    /// but not a link at the end.
    pub fn of(path: &Path) -> Result<Self> {
        let id =
            platform::path_identity(path).with_context(|| format!("reading {}", path.display()))?;
        Ok(Self {
            file: id.file,
            volume: id.volume,
        })
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Journal {
    kind: String,
    version: u32,
    /// Made up when the pack began and kept in this computer's record of it
    /// too, so the record vouches for this journal and for no other one
    /// that names the same archive and folder.
    #[serde(default)]
    pub id: String,
    /// The folder being packed, canonical.
    pub source: PathBuf,
    /// Which folder that was when the pack began. A resume goes on only in
    /// the same one: a path can come to name another folder, through a
    /// link put where a parent was.
    pub source_id: FolderId,
    /// The folder itself as it was before anything was removed from it,
    /// for a restore to give back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<Own>,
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
    /// The restore puts the files back into a folder the person named,
    /// because this computer had no record of the pack. Nothing in that
    /// folder is the pack's to change, so the restore only adds to it:
    /// a file there that holds an entry's bytes stays as it is, and only
    /// folders the extraction creates get a mode and a time.
    #[serde(default, skip_serializing_if = "is_false")]
    pub adopted: bool,
    /// The extraction back into the folder completed. From here on the
    /// archive is gone and the files are the folder's, so nothing is looked
    /// for any more: only the folders' modes and times and the record are
    /// left.
    #[serde(default, skip_serializing_if = "is_false")]
    pub extracted: bool,
}

pub(super) fn secs(t: Option<SystemTime>) -> Option<i64> {
    t.and_then(fsutil::epoch_secs)
}

pub(super) fn time(secs: Option<i64>) -> Option<SystemTime> {
    secs.and_then(fsutil::from_epoch_secs)
}

/// Lets the test suite have a save fail once the new journal is in place,
/// as it does when the flush of its folder fails after the rename:
/// `HATCHZIP_PACK_FAIL_SAVE=<n>` fails the save after `n` others. Debug
/// builds only.
fn fail_after_save(path: &Path) -> Result<()> {
    static SAVES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let Some(nth) = super::knob("HATCHZIP_PACK_FAIL_SAVE").and_then(|n| n.parse::<u32>().ok())
    else {
        return Ok(());
    };
    if SAVES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == nth {
        bail!(
            "saving {}: the test asked for this save to fail after it was written",
            path.display()
        );
    }
    Ok(())
}

/// A new id for a pack: 128 bits from the system's random source, by way of
/// the keys the standard library seeds its hashers with.
pub(super) fn new_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let part = || {
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    };
    format!("{:016x}{:016x}", part(), part())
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
    /// `source` is the folder's canonical path and which folder it is.
    pub fn new(
        id: String,
        (source, source_id): (&Path, FolderId),
        archive: &Path,
        method: Method,
        zip64: bool,
        folders: Vec<Folder>,
        own: Option<Own>,
    ) -> Self {
        let (method, level) = match method {
            Method::Store => ("store", 0),
            Method::Deflate(level) => ("deflate", level),
        };
        Self {
            kind: KIND.into(),
            version: VERSION,
            id,
            own,
            source: source.to_path_buf(),
            source_id,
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
            adopted: false,
            extracted: false,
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
        fsutil::write_atomic(path, &bytes).with_context(|| format!("saving {}", path.display()))?;
        fail_after_save(path)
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
        if let Some(k) = self.kept.iter().find(|k| !names.contains(k.name.as_str())) {
            return Err(format!("'{}' kept but not packed", k.name));
        }
        for f in &self.folders {
            if !inside(&f.name) {
                return Err(format!("the folder name '{}'", f.name));
            }
            // A file and a folder cannot share a name, and a restore that
            // read one name twice would put back two things at one path.
            if !names.insert(f.name.as_str()) {
                return Err(format!("'{}' listed twice", f.name));
            }
        }
        if self.extracted && !(self.done && self.restoring) {
            return Err("an extraction back that was never started".into());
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
            new_id(),
            (Path::new("/data/site"), FolderId { file: 1, volume: 1 }),
            Path::new("/data/site.zip"),
            Method::Deflate(6),
            false,
            vec![Folder {
                name: "docs".into(),
                mode: 0o40755,
                mtime: None,
            }],
            Some(Own {
                mode: 0o40700,
                mtime: Some(1_000_000_000),
            }),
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
        // The folder's own permissions and time, and the id its record
        // holds too.
        assert_eq!(back.own, j.own);
        assert_eq!(back.id.len(), 32);
        assert_eq!(back.id, j.id);
        assert_ne!(new_id(), new_id());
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
            (
                "listed twice",
                Box::new(|j| {
                    let docs = j.folders[0].clone();
                    j.folders.push(docs);
                }),
            ),
            (
                "listed twice",
                Box::new(|j| j.folders[0].name = "a.txt".into()),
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
