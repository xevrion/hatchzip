//! `hatchzip convert`: an archive into a ZIP, on a disk without room for
//! both. The archive is extracted in place into a work folder next to the
//! ZIP, then the work folder is packed with its files removed as they go
//! in (`pack --remove-sources`). Each half runs as it does on its own, with
//! its own journal, record and resume; what is here only decides which half
//! a run is in, checks up front what either half would refuse later, and
//! cleans up after both.
//!
//! The journal here only routes. It never vouches for a removal: the
//! extraction and the pack each check their own journal against their own
//! record. Its own record is still needed before a run starts the pack,
//! since a fresh pack removes every file in the work folder.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::archive::Kind;
use crate::engine::{Job, crash_point};
use crate::pack::Method;
use crate::pack::remove::{self, FolderId, Unsafe};
use crate::session::{self, SpacePlan};
use crate::{chosen, fsutil, platform};

/// Added to the ZIP's name for the journal.
pub const JOURNAL_SUFFIX: &str = ".hatchzip-convert";
/// Added to the ZIP's name for the work folder.
pub const WORK_SUFFIX: &str = ".hatchzip-converting";

const KIND: &str = "hatchzip-convert";
const VERSION: u32 = 1;

/// Where a conversion keeps everything, all named after the ZIP.
pub struct Places {
    /// The archive's first volume, absolute.
    pub archive: PathBuf,
    /// The ZIP, its folder canonical.
    pub out: PathBuf,
    pub work: PathBuf,
    pub journal: PathBuf,
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

impl Places {
    pub fn new(archive: &Path, out: &Path) -> Self {
        Self {
            archive: archive.to_path_buf(),
            out: out.to_path_buf(),
            work: suffixed(out, WORK_SUFFIX),
            journal: suffixed(out, JOURNAL_SUFFIX),
        }
    }
}

/// `game.7z`, `game.tar.gz` and `game.part1.rar` become `game.zip` next to
/// them.
pub fn default_out(primary: &Path) -> PathBuf {
    let mut s = session::default_output(primary).into_os_string();
    s.push(".zip");
    PathBuf::from(s)
}

/// The ZIP for `primary`: `given`, or [`default_out`]. A folder means the
/// default name inside it. Its folder has to exist and its name has to end
/// in `.zip`.
pub fn out_path(primary: &Path, given: Option<&Path>) -> Result<PathBuf> {
    let default = default_out(primary);
    let given = given.unwrap_or(&default);
    let absolute: PathBuf = std::path::absolute(given)
        .with_context(|| format!("resolving {}", platform::shown_path(given)))?
        .components()
        .collect();
    let (folder, name) = if absolute.is_dir() {
        (
            absolute.clone(),
            default.file_name().unwrap_or_default().to_os_string(),
        )
    } else {
        match (absolute.parent(), absolute.file_name()) {
            (Some(p), Some(n)) => (p.to_path_buf(), n.to_os_string()),
            _ => bail!(
                "{} is not a file name for the ZIP",
                platform::shown_path(given)
            ),
        }
    };
    if !Path::new(&name)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
    {
        bail!(
            "convert writes a ZIP; name it {}.zip. Nothing was modified",
            Path::new(&name)
                .file_stem()
                .unwrap_or(&name)
                .to_string_lossy()
        );
    }
    let folder = fs::canonicalize(&folder).with_context(|| {
        format!(
            "the folder for the ZIP, {}, cannot be opened. Nothing was modified",
            platform::shown_path(&folder)
        )
    })?;
    Ok(folder.join(name))
}

/// Which half a conversion is in.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// The archive is being extracted into the work folder.
    Extracting,
    /// The extraction is complete; the work folder is being packed.
    Packing,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ListedKind {
    File,
    Dir,
    Link,
}

/// An entry of the archive as it was listed before anything was extracted.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Listed {
    pub path: PathBuf,
    pub kind: ListedKind,
    #[serde(default)]
    pub size: u64,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Journal {
    kind: String,
    version: u32,
    id: String,
    pub archive: PathBuf,
    pub out: PathBuf,
    /// The deflate level, or none for stored.
    level: Option<u32>,
    /// The ZIP is encrypted.
    pub encrypt: bool,
    pub phase: Phase,
    /// Which folder the work folder was when it was made, by this run and
    /// with nothing at its name before. The extraction and a fresh pack go
    /// on only in that one: anything else at the name may be a link to a
    /// folder of the user's, which the pack would empty.
    work_id: FolderId,
    /// The pack has been started on the work folder, so a ZIP at its name
    /// is the pack's. Before that, one is someone else's.
    #[serde(default)]
    pub pack_started: bool,
    /// The name `--restore` is giving the work folder, saved before the
    /// rename so a run after a crash can still say where the files are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    given_back: Option<PathBuf>,
    /// The archive's download mark as hex, read before anything was cut,
    /// for the ZIP; see [`crate::download_mark`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mark: Option<String>,
    /// What the extraction has to have left in the work folder once it is
    /// complete.
    pub entries: Vec<Listed>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

impl Journal {
    pub fn method(&self) -> Method {
        self.level.map_or(Method::Store, Method::Deflate)
    }

    /// The journal next to `places.out`, if there is one. One this computer
    /// has no record of starting is refused: a resume may start a pack that
    /// removes every file in the work folder.
    pub fn load(places: &Places) -> Result<Option<Self>> {
        let bytes = match fs::read(&places.journal) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("reading {}", platform::shown_path(&places.journal)));
            }
        };
        let journal: Self = serde_json::from_slice(&bytes)
            .ok()
            .filter(|j: &Self| j.kind == KIND)
            .with_context(|| {
                format!(
                    "{} is not a conversion journal HatchZip can read. Nothing was modified",
                    platform::shown_path(&places.journal)
                )
            })?;
        if journal.version > VERSION {
            bail!(
                "{} was written by a newer HatchZip. Run that version to go on. Nothing was \
                 modified",
                platform::shown_path(&places.journal)
            );
        }
        if !fsutil::same_path(&journal.out, &places.out)
            || !fsutil::same_path(&journal.archive, &places.archive)
        {
            bail!(
                "{} belongs to a conversion of {} into {}. Run that command again to go on. \
                 Nothing was modified",
                platform::shown_path(&places.journal),
                platform::shown_path(&journal.archive),
                platform::shown_path(&journal.out)
            );
        }
        if !chosen::converting(&journal.archive, &journal.out, &journal.id) {
            bail!(
                "{} has no record on this computer of being started here, so HatchZip does not \
                 follow it. Nothing was modified. What it left can still be finished by hand: \
                 `hatchzip extract` or `hatchzip restore` on the archive if it is still there, \
                 `hatchzip pack --finish` or `pack --restore` on {} if its pack began",
                platform::shown_path(&places.journal),
                platform::shown_path(&places.out)
            );
        }
        Ok(Some(journal))
    }

    fn save(&self, places: &Places) -> Result<()> {
        fsutil::write_atomic(&places.journal, &serde_json::to_vec(self)?)
    }

    /// Refuses to go on unless the work folder is still the one this
    /// conversion made: a real folder, not a link, with the same id.
    pub fn check_work(&self, places: &Places) -> Result<()> {
        let ours = fs::symlink_metadata(&places.work).is_ok_and(|m| m.is_dir())
            && FolderId::of(&places.work).is_ok_and(|id| id == self.work_id);
        if !ours {
            bail!(
                "{} is not the work folder this conversion made: it was replaced, moved or \
                 linked elsewhere, so nothing is extracted into it or packed from it. Put the \
                 folder back, or run the command with --restore. Nothing was modified",
                platform::shown_path(&places.work)
            );
        }
        Ok(())
    }

    /// The ZIP is the pack's: the pack was started, and so nothing else
    /// at its name is taken for it.
    pub fn packed(&self, places: &Places) -> bool {
        self.pack_started
            && places.out.is_file()
            && fs::symlink_metadata(suffixed(&places.out, remove::JOURNAL_SUFFIX)).is_err()
    }

    fn refuse_out_taken(&self, places: &Places) -> Result<()> {
        if fs::symlink_metadata(&places.out).is_ok() {
            bail!(
                "{} appeared while the archive was being converted into that name, and convert \
                 never writes over anything. Move it away and run the same command again. \
                 Nothing was modified",
                platform::shown_path(&places.out)
            );
        }
        Ok(())
    }

    /// Before a pack that starts afresh: the work folder is still this
    /// conversion's, nothing is at the ZIP's name unless this pack put it
    /// there, and the journal says the pack was started.
    pub fn start_pack(&mut self, places: &Places) -> Result<()> {
        self.check_work(places)?;
        if !self.pack_started {
            self.refuse_out_taken(places)?;
            self.pack_started = true;
            self.save(places)?;
        }
        Ok(())
    }

    /// The extraction is complete: from here a run packs.
    pub fn set_packing(&mut self, places: &Places) -> Result<()> {
        crash_point("convert-before-packing");
        self.refuse_out_taken(places)?;
        self.phase = Phase::Packing;
        self.save(places)?;
        crash_point("convert-after-packing");
        Ok(())
    }

    /// Checks that the extraction left everything it listed in the work
    /// folder, for a run that finds neither the archive nor its journal: an
    /// extraction removes both when it completes, before this journal could
    /// say so. Anything missing means the archive was moved instead, and
    /// nothing is packed.
    pub fn check_extracted(&self, places: &Places) -> Result<()> {
        for e in &self.entries {
            let path = places.work.join(&e.path);
            let meta = fs::symlink_metadata(&path);
            let there = match (e.kind, &meta) {
                (ListedKind::File, Ok(m)) => m.is_file() && m.len() == e.size,
                (ListedKind::Dir, Ok(m)) => m.is_dir(),
                (ListedKind::Link, Ok(_)) => true,
                (_, Err(_)) => false,
            };
            if !there {
                bail!(
                    "{} and its extraction journal are gone, but {} is not in {} as the \
                     archive listed it, so the extraction did not complete. If the archive was \
                     moved, put it back and run the same command again. Nothing was modified",
                    platform::shown_path(&self.archive),
                    platform::shown_path(&e.path),
                    platform::shown_path(&places.work)
                );
            }
        }
        Ok(())
    }

    /// Ends a conversion whose pack is complete: gives the ZIP the
    /// archive's download mark, then removes the journal and the record.
    /// Returns what went wrong with the mark, which never stops it.
    pub fn finish(self, places: &Places) -> Result<Option<String>> {
        let warning = self.mark.as_deref().and_then(unhex).and_then(|mark| {
            let given = fs::OpenOptions::new()
                .write(true)
                .open(&places.out)
                .and_then(|f| platform::mark_download(&f, &mark));
            given.err().map(|e| {
                format!(
                    "the archive's download mark (its Zone.Identifier stream) could not be given \
                     to {} ({e})",
                    platform::shown_path(&places.out)
                )
            })
        });
        crash_point("convert-before-forget");
        discard(places)?;
        Ok(warning)
    }
}

/// Removes the journal, then the record.
pub fn discard(places: &Places) -> Result<()> {
    match fs::remove_file(&places.journal) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(e)
                .with_context(|| format!("removing {}", platform::shown_path(&places.journal)));
        }
        _ => {}
    }
    crash_point("convert-after-forget");
    chosen::forget_convert(&places.out);
    Ok(())
}

/// What a new conversion takes, before anything is touched.
pub struct Plan {
    /// Free space the extraction needs at its busiest.
    pub extract_needs: u64,
    /// How much less is free once the archive is extracted: the files take
    /// this much more than the archive did.
    pub grows: u64,
    /// Free space the pack then needs.
    pub pack_needs: u64,
    /// The higher of the two moments.
    pub needed: u64,
    pub free: u64,
    pub keep_free: u64,
}

impl Plan {
    pub fn fits(&self) -> bool {
        self.free >= self.needed.saturating_add(self.keep_free)
    }
}

/// The free space a conversion of `job` needs, from the extraction's own
/// plan `space` and what pack needs for the largest file the archive lists.
pub fn plan(job: &Job, space: &SpacePlan, method: Method, encrypt: bool) -> Plan {
    let items = || job.units.iter().flat_map(|u| &u.items);
    let name = |p: &Path| p.to_string_lossy().len() as u64;
    let largest = items()
        .filter_map(|i| match i.kind {
            Kind::File => Some(remove::worst_entry(
                name(&i.path),
                Some((i.size, true)),
                method,
                encrypt,
            )),
            Kind::Symlink => Some(remove::worst_entry(
                name(&i.path),
                Some((i.size, false)),
                method,
                encrypt,
            )),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    // Every folder on the way to an entry is one in the ZIP, listed or not.
    let mut folders = BTreeSet::new();
    for i in items() {
        if i.kind == Kind::Dir {
            folders.insert(i.path.clone());
        }
        folders.extend(i.path.ancestors().skip(1).map(Path::to_path_buf));
    }
    folders.remove(Path::new(""));
    let (index, journal) = remove::room_for(
        items()
            .filter(|i| i.kind != Kind::Dir)
            .map(|i| name(&i.path)),
        folders.iter().map(|f| name(f)),
        encrypt,
    );
    let pack_needs = largest + index + 2 * journal;
    let grows = space
        .normal_needs
        .saturating_sub(job.storage.original_len());
    Plan {
        extract_needs: space.in_place_needs,
        grows,
        pack_needs,
        needed: space.in_place_needs.max(grows.saturating_add(pack_needs)),
        free: space.free,
        keep_free: space.keep_free,
    }
}

/// Refuses, before anything is touched, what either half would refuse
/// once the other had run. `encrypt` is the choice made for the ZIP, if
/// one was.
pub fn check(places: &Places, job: &Job, encrypt: Option<bool>) -> Result<()> {
    check_names_free(places)?;
    let folder = places.out.parent().unwrap_or(Path::new("."));
    if !fsutil::same_filesystem(&places.archive, folder) {
        bail!(
            "{} is on another drive than {}. Converting frees the archive's space for the ZIP, \
             so the ZIP has to be on the archive's own drive. Nothing was modified",
            platform::shown_path(&places.out),
            platform::shown_path(&places.archive)
        );
    }
    match remove::unsafe_place(folder, folder) {
        Some(Unsafe::Unreliable(what)) => bail!(
            "{} is on {what}. HatchZip removes no files there, so it cannot pack the extracted \
             files with their space freed; extract the archive and pack it with --keep-source \
             instead. Nothing was modified",
            platform::shown_path(folder)
        ),
        Some(Unsafe::Synced(root)) => bail!(
            "{} is inside {root}, a folder a cloud service keeps in sync, where HatchZip \
             removes no files. Convert the archive somewhere else. Nothing was modified",
            platform::shown_path(folder)
        ),
        None => {}
    }
    if let Some(why) = job.in_place_refusal() {
        bail!("{why}. convert extracts in place, so it cannot convert this archive");
    }
    for item in job.units.iter().flat_map(|u| &u.items) {
        let shown = crate::one_line(&item.path);
        match &item.kind {
            Kind::HardLink(_) => {
                bail!("'{shown}' is a hard link, which a ZIP cannot hold. Nothing was modified")
            }
            Kind::Symlink if !platform::LINKS_COME_BACK => bail!(
                "'{shown}' is a symbolic link, which extraction on this system writes as a small \
                 text file that pack refuses. Nothing was modified"
            ),
            _ => {}
        }
        for c in item.path.iter() {
            if let Some(why) = crate::pack::name_refusal(&c.to_string_lossy()) {
                bail!("'{shown}' cannot go into the ZIP: {why}. Nothing was modified");
            }
        }
    }
    if encrypt.is_none() && job.units.iter().any(|u| u.encrypted) {
        bail!(
            "the archive is encrypted. Pass --encrypt to protect the ZIP with a password too, or \
             --no-encrypt to make a ZIP anyone can open. Nothing was modified"
        );
    }
    Ok(())
}

/// Refuses a new conversion when anything is at the ZIP's name, the work
/// folder's or the pack's journal or work file: none is ever written over
/// or mixed with.
pub fn check_names_free(places: &Places) -> Result<()> {
    let pack_journal = suffixed(&places.out, remove::JOURNAL_SUFFIX);
    let pack_work = suffixed(&places.out, remove::WORK_SUFFIX);
    for (path, what) in [
        (&places.out, "the ZIP"),
        (&places.work, "the work folder"),
        (&pack_journal, "the pack's journal"),
        (&pack_work, "the ZIP being written"),
    ] {
        if fs::symlink_metadata(path).is_ok() {
            bail!(
                "{} already exists, and convert never writes over anything. It would be {what}; \
                 choose another name with -o, or move it away. Nothing was modified",
                platform::shown_path(path)
            );
        }
    }
    Ok(())
}

/// Starts a conversion: the record, the work folder, then the journal.
/// Nothing else is touched.
pub fn begin(places: &Places, job: &Job, method: Method, encrypt: bool) -> Result<Journal> {
    let id = crate::pack::new_id();
    chosen::remember_convert(&places.archive, &places.out, &id)?;
    crash_point("convert-after-record");
    // Made here, never found: `create_dir` fails on anything already at
    // the name, a link included, and follows none.
    fs::create_dir(&places.work).with_context(|| {
        format!(
            "making the work folder {}. Nothing was modified",
            platform::shown_path(&places.work)
        )
    })?;
    let work_id = FolderId::of(&places.work)?;
    // The mark is a courtesy: one that can't be read is left out.
    let mark = platform::download_mark(&places.archive)
        .ok()
        .flatten()
        .map(|m| hex(&m));
    let entries = job
        .units
        .iter()
        .flat_map(|u| &u.items)
        .map(|i| Listed {
            path: i.path.clone(),
            kind: match i.kind {
                Kind::Dir => ListedKind::Dir,
                Kind::Symlink | Kind::HardLink(_) => ListedKind::Link,
                Kind::File => ListedKind::File,
            },
            size: i.size,
        })
        .collect();
    let journal = Journal {
        kind: KIND.into(),
        version: VERSION,
        id,
        archive: places.archive.clone(),
        out: places.out.clone(),
        level: match method {
            Method::Store => None,
            Method::Deflate(level) => Some(level),
        },
        encrypt,
        phase: Phase::Extracting,
        work_id,
        pack_started: false,
        given_back: None,
        mark,
        entries,
    };
    journal.save(places)?;
    crash_point("convert-after-journal");
    Ok(journal)
}

impl Journal {
    /// Gives the work folder the name an extraction of the archive would
    /// have had (`game`, or `game (2)` and on if that is taken), for a
    /// conversion stopped for good. The name is saved first, so a run after
    /// a crash here still finds it. `None` if there is no work folder and
    /// none was given back.
    pub fn give_back(&mut self, places: &Places) -> Result<Option<PathBuf>> {
        if fs::symlink_metadata(&places.work).is_err() {
            return Ok(self
                .given_back
                .clone()
                .filter(|to| fs::symlink_metadata(to).is_ok()));
        }
        let base = session::default_output(&places.archive);
        let folder = places.out.parent().unwrap_or(Path::new("."));
        let name = base.file_name().unwrap_or_default().to_string_lossy();
        for n in 1..=1000 {
            let to = if n == 1 {
                folder.join(&*name)
            } else {
                folder.join(format!("{name} ({n})"))
            };
            if fs::symlink_metadata(&to).is_ok() {
                continue;
            }
            self.given_back = Some(to.clone());
            self.save(places)?;
            match platform::rename_no_replace(&places.work, &to) {
                Ok(()) => {
                    fsutil::sync_dir(folder)?;
                    crash_point("convert-after-give-back");
                    return Ok(Some(to));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "renaming {} to {}",
                            platform::shown_path(&places.work),
                            platform::shown_path(&to)
                        )
                    });
                }
            }
        }
        bail!(
            "every name from {name} to {name} (1000) is taken next to {}, so the files stay in {}",
            platform::shown_path(&places.out),
            platform::shown_path(&places.work)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mark_comes_back_from_hex() {
        let mark = b"[ZoneTransfer]\r\nZoneId=3\r\n\xff\x00";
        assert_eq!(unhex(&hex(mark)).unwrap(), mark);
        assert!(unhex("abc").is_none());
    }

    #[test]
    fn the_zip_is_named_after_the_archive() {
        for (archive, zip) in [
            ("/d/game.7z", "/d/game.zip"),
            ("/d/game.tar.gz", "/d/game.zip"),
            ("/d/game.7z.001", "/d/game.zip"),
        ] {
            assert_eq!(default_out(Path::new(archive)), Path::new(zip), "{archive}");
        }
    }
}
