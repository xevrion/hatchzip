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

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::archive::Kind;
use crate::archive::names::NameEncoding;
use crate::engine::{DAMAGED_LIST, Job, crash_point};
use crate::pack::Method;
use crate::pack::SavedId;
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

    /// The folder all of it is in.
    fn folder(&self) -> &Path {
        self.out.parent().unwrap_or(Path::new("."))
    }

    fn pack_journal(&self) -> PathBuf {
        suffixed(&self.out, remove::JOURNAL_SUFFIX)
    }
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// A real folder with nothing in it.
fn is_empty_folder(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
        && fs::read_dir(path).is_ok_and(|mut d| d.next().is_none())
}

/// `game.7z`, `game.tar.gz` and `game.part1.rar` become `game.zip` next to
/// them, and one compressed file, `game.img.xz`, becomes `game.img.zip`.
pub fn default_out(primary: &Path) -> PathBuf {
    if let Some(name) = compressed_file_name(primary) {
        return primary.with_file_name(name + ".zip");
    }
    let mut s = session::default_output(primary).into_os_string();
    s.push(".zip");
    PathBuf::from(s)
}

/// The name an earlier HatchZip gave the ZIP of one compressed file,
/// `game.img.xz-extracted.zip`, which a conversion it began may still be
/// under. `None` for any other archive, whose ZIP is named as it was.
pub fn earlier_default_name(primary: &Path) -> Option<std::ffi::OsString> {
    compressed_file_name(primary)?;
    let mut name = session::default_output(primary).file_name()?.to_owned();
    name.push(".zip");
    Some(name)
}

/// `game.img` for `game.img.xz` or a part of `game.img.xz.001`. `None` for a
/// compressed tar and for any other archive, which [`session::default_output`]
/// names; it knows no ending for one compressed file and adds `-extracted`.
fn compressed_file_name(primary: &Path) -> Option<String> {
    let name = primary.file_name()?.to_string_lossy();
    let name = match name.rsplit_once('.') {
        Some((stem, n)) if n.len() >= 3 && n.bytes().all(|b| b.is_ascii_digit()) => stem,
        _ => &name,
    };
    let (stem, ext) = name.rsplit_once('.')?;
    let compressed = ["xz", "zst", "zstd", "gz", "gzip", "bz2"]
        .iter()
        .any(|x| ext.eq_ignore_ascii_case(x));
    (compressed
        && !stem.to_ascii_lowercase().ends_with(".tar")
        && !stem.chars().all(|c| c == '.' || c == ' '))
    .then(|| stem.to_owned())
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
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub path: PathBuf,
    pub kind: ListedKind,
    #[serde(default)]
    pub size: u64,
}

/// The archive as it was when the conversion was planned. The extraction's
/// own journal binds it to the archive only once it exists, and until then
/// another file may be put at the archive's name.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Planned {
    /// The bytes in all its volumes.
    len: u64,
    encrypted: bool,
    /// What its names were read as, if they needed reading as anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names: Option<NameEncoding>,
    /// Whether `names` was detected rather than given with
    /// `--name-encoding`. A resume then detects again, and leaves names that
    /// are valid UTF-8 as they are.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub names_auto: bool,
    entries: Vec<Listed>,
}

impl Planned {
    fn of(job: &Job) -> Self {
        Self {
            len: job.storage.original_len(),
            encrypted: job.units.iter().any(|u| u.encrypted),
            names: job.name_encoding(),
            names_auto: job.names_auto(),
            entries: job
                .units
                .iter()
                .flat_map(|u| &u.items)
                .map(|i| Listed {
                    path: i.path.clone(),
                    kind: match i.kind {
                        Kind::Dir => ListedKind::Dir,
                        Kind::Symlink | Kind::HardLink(_) => ListedKind::Link,
                        Kind::File | Kind::FileCopy(_) => ListedKind::File,
                    },
                    size: i.size,
                })
                .collect(),
        }
    }

    /// Refuses `job`, about to be extracted for the first time, unless it
    /// is the archive that was planned, and checks it as [`check`] did.
    pub fn check(&self, job: &Job) -> Result<()> {
        let now = Self::of(job);
        if now.len != self.len || now.encrypted != self.encrypted || now.entries != self.entries {
            bail!(
                "{} is not the archive this conversion was planned for: it was changed or \
                 replaced since. Put that archive back and run the same command again, or run it \
                 with --restore to stop the conversion. Nothing was modified",
                platform::shown_path(job.storage.primary())
            );
        }
        // The choice for an encrypted archive was made when it was planned.
        check_archive(job, Some(self.encrypted))
    }
}

/// What the pack said it finished, saved before the pack's own journal
/// goes: from then on only this tells its ZIP from a file someone put at
/// the same name.
#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
struct Packed {
    /// The ZIP's file number, which it keeps through a rename and a remount.
    file: u64,
    size: u64,
    /// It holds every file and link the archive listed. `pack --finish`
    /// makes one that does not.
    whole: bool,
}

/// What is known of the ZIP; see [`Journal::zip`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zip {
    /// The pack has finished none, so whatever is at the name is someone
    /// else's.
    None,
    /// The result of the conversion.
    Whole,
    /// The pack's, with only part of the files.
    Part,
    /// The pack finished one and it is no longer there.
    Gone,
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
    /// folder of the user's, which the pack would empty. None until it is
    /// made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_id: Option<SavedId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    packed: Option<Packed>,
    /// The name `--restore` is giving the work folder, saved before the
    /// rename so a run after a crash can still say where the files are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    given_back: Option<PathBuf>,
    /// The archive's download mark as hex, read before anything was cut,
    /// for the ZIP; see [`crate::download_mark`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mark: Option<String>,
    pub planned: Planned,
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
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The work folder was made, and which one it is saved.
    pub fn made_work(&self) -> bool {
        self.work_id.is_some()
    }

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

    /// The conversion a pack of `source` into `archive` is the second half
    /// of, if this computer recorded starting one.
    fn of_pack(archive: &Path, source: &Path) -> Option<(Places, Self)> {
        let bytes = fs::read(suffixed(archive, JOURNAL_SUFFIX)).ok()?;
        let journal: Self = serde_json::from_slice(&bytes).ok()?;
        let places = Places::new(&journal.archive, archive);
        (journal.kind == KIND
            && journal.version <= VERSION
            && journal.phase == Phase::Packing
            && fsutil::same_path(&journal.out, archive)
            && fsutil::same_path(&places.work, source)
            && chosen::converting(&journal.archive, &journal.out, &journal.id))
        .then_some((places, journal))
    }

    fn save(&self, places: &Places) -> Result<()> {
        fsutil::write_atomic(&places.journal, &serde_json::to_vec(self)?)
    }

    /// Saves the journal of a new conversion, never over another one's:
    /// another run may have begun while this one waited for its answer.
    fn create(&self, places: &Places) -> Result<()> {
        let tmp = suffixed(&places.journal, &format!(".{}", &self.id[..8]));
        let mut owns_tmp = false;
        let created = (|| -> io::Result<()> {
            let mut f = platform::create_new_no_follow(&tmp)?;
            owns_tmp = true;
            f.write_all(&serde_json::to_vec(self)?)?;
            f.sync_all()?;
            // Closed before the rename, which Windows refuses on an open file.
            drop(f);
            platform::rename_no_replace(&tmp, &places.journal)?;
            owns_tmp = false;
            platform::flush_renamed(&places.journal)
        })();
        match created {
            Ok(()) => fsutil::sync_dir(places.folder()),
            Err(e) => {
                if owns_tmp {
                    let _ = fs::remove_file(&tmp);
                }
                if e.kind() == io::ErrorKind::AlreadyExists {
                    bail!(
                        "another run began this conversion in the meantime. Run the same command \
                         again to go on with it once that run has stopped. This one modified \
                         nothing"
                    );
                }
                Err(e).with_context(|| {
                    format!(
                        "writing {}. Nothing was modified",
                        platform::shown_path(&places.journal)
                    )
                })
            }
        }
    }

    /// Makes the work folder and saves which one it is. An empty folder at
    /// its name is taken: a run killed before it could save the id left it,
    /// or it is as good as a new one.
    fn make_work(&mut self, places: &Places) -> Result<()> {
        match fs::create_dir(&places.work) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && is_empty_folder(&places.work) => {
            }
            made => made.with_context(|| {
                format!(
                    "making the work folder {}. Nothing was modified",
                    platform::shown_path(&places.work)
                )
            })?,
        }
        crash_point("convert-folder-made");
        self.work_id = Some(FolderId::of(&places.work)?.saved(&places.work, places.folder()));
        self.save(places)
    }

    /// The work folder is the one this conversion made: a real folder, not
    /// a link, with the same id.
    fn work_is_ours(&self, places: &Places) -> bool {
        fs::symlink_metadata(&places.work).is_ok_and(|m| m.is_dir())
            && self
                .work_id
                .is_some_and(|id| id.is(&places.work, places.folder()))
    }

    /// Refuses to go on unless the work folder is this conversion's.
    pub fn check_work(&self, places: &Places) -> Result<()> {
        if self.work_is_ours(places) {
            return Ok(());
        }
        let work = platform::shown_path(&places.work);
        if !exists(&places.work) {
            bail!(
                "{work}, the folder this conversion works in, is gone. Put it back and run the \
                 same command again, or run it with --restore to stop the conversion. Nothing \
                 was modified"
            );
        }
        bail!(
            "{work} is not the work folder this conversion made: it was replaced, moved or \
             linked elsewhere, so nothing is extracted into it or packed from it. Put the \
             original folder back and run the same command again. If it is gone for good, move \
             this one away and run the command with --restore. Nothing was modified"
        );
    }

    /// Before an extraction: the work folder, made now if a run was killed
    /// before it could.
    pub fn ready_work(&mut self, places: &Places) -> Result<()> {
        if self.work_id.is_none() {
            self.make_work(places)?;
        }
        self.check_work(places)
    }

    /// What is known of the ZIP, by what the pack said it finished and never
    /// by there being a file at its name.
    pub fn zip(&self, places: &Places) -> Zip {
        // A pack that still has its journal finishes itself.
        let Some(packed) = self.packed.filter(|_| !exists(&places.pack_journal())) else {
            return Zip::None;
        };
        let there = fs::symlink_metadata(&places.out).is_ok_and(|m| m.is_file())
            && platform::path_identity(&places.out)
                .is_ok_and(|id| id.file == packed.file && id.size == packed.size);
        match (there, packed.whole) {
            (false, _) => Zip::Gone,
            (true, true) => Zip::Whole,
            (true, false) => Zip::Part,
        }
    }

    fn refuse_out_taken(&self, places: &Places) -> Result<()> {
        if exists(&places.out) {
            bail!(
                "{} appeared while the archive was being converted into that name, and convert \
                 never writes over anything. Move it away and run the same command again. \
                 Nothing was modified",
                platform::shown_path(&places.out)
            );
        }
        Ok(())
    }

    /// Before a pack that starts afresh: the work folder is this
    /// conversion's and still holds all of the archive, and nothing is at
    /// the ZIP's name.
    pub fn check_unpacked(&self, places: &Places) -> Result<()> {
        self.check_work(places)?;
        let gone = self.missing(places, false).count();
        if gone > 0 {
            let first = self.missing(places, false).next().unwrap_or(Path::new(""));
            if self.went_past_damage(places) {
                return Err(past_damage(first, places));
            }
            bail!(
                "{} is no longer in {}{}, so a ZIP of that folder would not be the archive. Put \
                 the files back and run the same command again, or run it with --restore to get \
                 what is there in a folder. Nothing was modified",
                platform::shown_path(first),
                platform::shown_path(&places.work),
                match gone {
                    1 => String::new(),
                    n => format!(", nor are {} other entries", n - 1),
                }
            );
        }
        self.refuse_out_taken(places)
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

    /// The entries of the archive that are not in the work folder, with
    /// `sizes` those whose file has another size too.
    pub fn missing<'a>(
        &'a self,
        places: &'a Places,
        sizes: bool,
    ) -> impl Iterator<Item = &'a Path> + 'a {
        let there =
            move |e: &&Listed| match (e.kind, fs::symlink_metadata(places.work.join(&e.path))) {
                (ListedKind::File, Ok(m)) => m.is_file() && (!sizes || m.len() == e.size),
                (ListedKind::Dir, Ok(m)) => m.is_dir(),
                (ListedKind::Link, Ok(_)) => true,
                // One that cannot be looked at, in a folder without permissions,
                // is there; the pack says what is wrong with it.
                (_, Err(e)) => !matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ),
            };
        self.planned
            .entries
            .iter()
            .filter(move |e| !there(e))
            .map(|e| e.path.as_path())
    }

    /// Every entry is out, so an archive at its name is a copy put back
    /// since: an extraction that has no journal and extracted everything
    /// has removed its own.
    pub fn all_extracted(&self, places: &Places) -> bool {
        !self.planned.entries.is_empty() && self.missing(places, true).next().is_none()
    }

    /// The person went past damaged entries with `extract --skip-damaged`
    /// on the work folder, which leaves this list there.
    pub fn went_past_damage(&self, places: &Places) -> bool {
        fs::read_dir(&places.work).is_ok_and(|d| {
            let (stem, ext) = DAMAGED_LIST.rsplit_once('.').unwrap_or((DAMAGED_LIST, ""));
            d.flatten().any(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.starts_with(stem) && name.ends_with(ext)
            })
        })
    }

    /// Checks that the extraction left everything it listed in the work
    /// folder, for a run that finds neither the archive nor its journal: an
    /// extraction removes both when it completes, before this journal could
    /// say so. Anything missing means the archive was moved instead, and
    /// nothing is packed.
    pub fn check_extracted(&self, places: &Places) -> Result<()> {
        let Some(first) = self.missing(places, true).next() else {
            return Ok(());
        };
        if self.went_past_damage(places) {
            return Err(past_damage(first, places));
        }
        bail!(
            "{} and its extraction journal are gone, but {} is not in {} as the archive listed \
             it, so the extraction did not complete. If the archive was moved, put it back and \
             run the same command again. Nothing was modified",
            platform::shown_path(&self.archive),
            platform::shown_path(first),
            platform::shown_path(&places.work),
        );
    }

    /// A `--restore` got as far as putting the pack's files back, or giving
    /// the work folder away, so only it can go on.
    pub fn restoring(&self, places: &Places) -> bool {
        (self.phase == Phase::Packing && remove::restoring(&places.out))
            || (!exists(&places.work) && self.given_back.as_ref().is_some_and(|to| exists(to)))
    }

    /// Removes the archive's folders from the work folder, and the work
    /// folder, where nothing is left in them: `pack --finish` packs the
    /// last file and leaves them. Follows no link and removes no file.
    pub fn remove_emptied(&self, places: &Places) {
        fn emptied(dir: &Path, rel: &Path, made: &HashSet<&Path>) {
            for child in fs::read_dir(dir).into_iter().flatten().flatten() {
                let rel = rel.join(child.file_name());
                if child.file_type().is_ok_and(|t| t.is_dir()) && made.contains(&*rel) {
                    emptied(&child.path(), &rel, made);
                    let _ = fs::remove_dir(child.path());
                }
            }
        }
        if !self.work_is_ours(places) {
            return;
        }
        // Every folder on the way to an entry was made, listed or not.
        let made = self
            .planned
            .entries
            .iter()
            .flat_map(|e| {
                e.path
                    .ancestors()
                    .skip(usize::from(e.kind != ListedKind::Dir))
            })
            .collect();
        emptied(&places.work, Path::new(""), &made);
        let _ = fs::remove_dir(&places.work);
    }

    /// Gives the ZIP the archive's download mark. A mark is a courtesy: what
    /// went wrong with it is returned, and stops nothing.
    fn mark_zip(&self, places: &Places) -> Option<String> {
        let mark = self.mark.as_deref().and_then(unhex)?;
        let given = fs::OpenOptions::new()
            .write(true)
            .open(&places.out)
            .and_then(|f| platform::mark_download(&f, &mark));
        given.err().map(|e| not_marked(&places.out, &e))
    }

    /// Gives the files in the work folder the mark, which `extract` would
    /// have given them and the extraction here left for the ZIP.
    fn mark_files(&self, places: &Places) -> Option<String> {
        let mark = self.mark.as_deref().and_then(unhex)?;
        let mut problem = None;
        for e in &self.planned.entries {
            let path = places.work.join(&e.path);
            if e.kind != ListedKind::File || !exists(&path) {
                continue;
            }
            if let Err(e) = mark_file(&path, &mark) {
                problem.get_or_insert_with(|| not_marked(&path, &e));
            }
        }
        problem
    }

    /// Ends a conversion whose pack is complete: gives the ZIP the
    /// archive's download mark, then removes the journal and the record.
    /// Returns what went wrong with the mark, which never stops it.
    pub fn finish(self, places: &Places) -> Result<Option<String>> {
        let warning = self.mark_zip(places);
        crash_point("convert-before-forget");
        self.discard(places)?;
        Ok(warning)
    }

    /// Removes the journal, then the record.
    pub fn discard(&self, places: &Places) -> Result<()> {
        match fs::remove_file(&places.journal) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(e).with_context(|| {
                    format!("removing {}", platform::shown_path(&places.journal))
                });
            }
            _ => {}
        }
        crash_point("convert-after-forget");
        chosen::forget_convert(&self.id);
        Ok(())
    }
}

fn past_damage(first: &Path, places: &Places) -> anyhow::Error {
    anyhow!(
        "{} is not in {}: the extraction went past damaged entries, and convert makes no ZIP \
         that lacks some of the archive. Run the command with --restore to get the other files \
         in a folder. Nothing was modified",
        platform::shown_path(first),
        platform::shown_path(&places.work)
    )
}

fn not_marked(path: &Path, e: &io::Error) -> String {
    format!(
        "the archive's download mark (its Zone.Identifier stream) could not be given to {} ({e})",
        platform::shown_path(path)
    )
}

/// Gives the file at `path` the mark and leaves its time as it was, since
/// writing the mark changes it.
fn mark_file(path: &Path, mark: &[u8]) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    let mut permissions = meta.permissions();
    let read_only = meta.is_file() && permissions.readonly();
    if read_only {
        // The attribute, on Windows, the only system with marks.
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }
    let marked = platform::open_existing_no_follow(path).and_then(|f| {
        platform::mark_download(&f, mark)?;
        f.set_modified(meta.modified()?)
    });
    if read_only {
        fs::set_permissions(path, meta.permissions())?;
    }
    marked
}

/// Notes in a conversion's journal that its pack finished `archive` from
/// `source` with `names` in it, for a pack that is one's second half. The
/// pack calls it before it forgets its own journal.
pub(crate) fn note_packed<'a>(
    archive: &Path,
    source: &Path,
    names: impl Iterator<Item = &'a str>,
) -> Result<()> {
    let Some((places, mut journal)) = Journal::of_pack(archive, source) else {
        return Ok(());
    };
    // A disk may give a name back in another form, so names are compared
    // folded. Where README and readme are two files, each needs its own.
    let mut held: HashMap<String, usize> = HashMap::new();
    for name in names {
        *held.entry(fsutil::fold_name(name)).or_default() += 1;
    }
    let name = |p: &Path| {
        let parts: Vec<_> = p.iter().map(|c| c.to_string_lossy()).collect();
        fsutil::fold_name(&parts.join("/"))
    };
    let listed: HashSet<&Path> = journal
        .planned
        .entries
        .iter()
        .filter(|e| e.kind != ListedKind::Dir)
        .map(|e| e.path.as_path())
        .collect();
    let whole = listed.into_iter().all(|p| {
        held.get_mut(&name(p))
            .is_some_and(|n| n.checked_sub(1).map(|left| *n = left).is_some())
    });
    let id = platform::path_identity(archive)
        .with_context(|| format!("reading {}", platform::shown_path(archive)))?;
    journal.packed = Some(Packed {
        file: id.file,
        size: id.size,
        whole,
    });
    journal.save(&places)
}

/// Whether a pack of `source` into `archive` is a conversion's second half.
pub(crate) fn is_packing(archive: &Path, source: &Path) -> bool {
    Journal::of_pack(archive, source).is_some()
}

/// Before `pack --restore` puts a conversion's files back: the work folder,
/// made again if the pack had removed it, is this conversion's. A folder
/// with anything in it that is not the one it made stays someone else's.
pub(crate) fn before_restore(archive: &Path, source: &Path) -> Result<()> {
    let Some((places, mut journal)) = Journal::of_pack(archive, source) else {
        return Ok(());
    };
    let unsaved = journal.packed.take().is_some();
    if !exists(&places.work) || (!journal.work_is_ours(&places) && is_empty_folder(&places.work)) {
        journal.make_work(&places)
    } else if unsaved {
        journal.save(&places)
    } else {
        Ok(())
    }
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
            Kind::File | Kind::FileCopy(_) => Some(remove::worst_entry(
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
    let freed = job
        .storage
        .original_len()
        .saturating_sub(space.shared.saturating_sub(space.snapshot));
    let grows = space.normal_needs.saturating_sub(freed);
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
    check_archive(job, encrypt)
}

/// The part of [`check`] that is about the archive itself.
fn check_archive(job: &Job, encrypt: Option<bool>) -> Result<()> {
    // The extraction would say so too, once the conversion had begun.
    for (part, _) in &job.storage.record() {
        if fs::symlink_metadata(part).is_ok_and(|m| m.is_symlink()) {
            bail!(
                "{} is a link. HatchZip changes the archive file itself, so convert the file the \
                 link points to instead. Nothing was modified",
                platform::shown_path(part)
            );
        }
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
    let pack_journal = places.pack_journal();
    let pack_work = suffixed(&places.out, remove::WORK_SUFFIX);
    for (path, what) in [
        (&places.out, "the ZIP"),
        (&places.work, "the work folder"),
        (&pack_journal, "the pack's journal"),
        (&pack_work, "the ZIP being written"),
    ] {
        if exists(path) {
            bail!(
                "{} already exists, and convert never writes over anything. It would be {what}; \
                 choose another name with -o, or move it away. Nothing was modified",
                platform::shown_path(path)
            );
        }
    }
    Ok(())
}

/// Starts a conversion: the record, the journal, then the work folder.
/// Nothing else is touched.
pub fn begin(places: &Places, job: &Job, method: Method, encrypt: bool) -> Result<Journal> {
    let id = crate::pack::new_id();
    let mut journal = Journal {
        kind: KIND.into(),
        version: VERSION,
        id: id.clone(),
        archive: places.archive.clone(),
        out: places.out.clone(),
        level: match method {
            Method::Store => None,
            Method::Deflate(level) => Some(level),
        },
        encrypt,
        phase: Phase::Extracting,
        work_id: None,
        packed: None,
        given_back: None,
        // The mark is a courtesy: one that can't be read is left out.
        mark: platform::download_mark(&places.archive)
            .ok()
            .flatten()
            .map(|m| hex(&m)),
        planned: Planned::of(job),
    };
    chosen::remember_convert(&places.archive, &places.out, &id)?;
    crash_point("convert-after-record");
    // Another run may have converted the archive while this one waited for
    // its answer.
    let begun = check_names_free(places).and_then(|()| journal.create(places));
    if let Err(e) = begun {
        chosen::forget_convert(&id);
        return Err(e);
    }
    crash_point("convert-journal-made");
    if let Err(e) = journal.make_work(places) {
        journal.discard(places)?;
        return Err(e);
    }
    crash_point("convert-after-journal");
    Ok(journal)
}

/// Takes back the start of the conversion `id` if nothing was extracted by
/// it: an extraction refused before it began leaves the archive as it was,
/// and then no journal or folder has a use.
pub fn undo_start(places: &Places, id: &str) -> Result<()> {
    let Some(mut journal) = Journal::load(places)? else {
        return Ok(());
    };
    let (_, paths) = session::locate(&places.archive)?;
    if journal.id != id
        || journal.phase != Phase::Extracting
        || paths.exists()
        || !exists(&places.archive)
        || !journal.work_is_ours(places)
        || !is_empty_folder(&places.work)
    {
        return Ok(());
    }
    // A kill from here on leaves a journal a run can go on from.
    journal.work_id = None;
    journal.save(places)?;
    if fs::remove_dir(&places.work).is_ok() {
        journal.discard(places)?;
    }
    Ok(())
}

impl Journal {
    /// Gives the work folder the name an extraction of the archive would
    /// have had (`game`, or `game (2)` and on if that is taken), for a
    /// conversion stopped for good. The name is saved first, so a run after
    /// a crash here still finds it. `None` if there is no work folder and
    /// none was given back; an empty one is removed instead. The files in
    /// it and a ZIP of part of them get the archive's download mark first,
    /// and what went wrong with that is returned too.
    pub fn give_back(&mut self, places: &Places) -> Result<(Option<PathBuf>, Option<String>)> {
        let mut warning = None;
        if self.zip(places) == Zip::Part {
            warning = self.mark_zip(places);
        }
        // Anything at the name before the folder was made is someone else's.
        let theirs = self.work_id.is_none() && !is_empty_folder(&places.work);
        if theirs || !exists(&places.work) {
            let to = self.given_back.clone().filter(|to| exists(to));
            return Ok((to, warning));
        }
        if is_empty_folder(&places.work) {
            fs::remove_dir(&places.work)
                .with_context(|| format!("removing {}", platform::shown_path(&places.work)))?;
            return Ok((None, warning));
        }
        self.check_work(places)?;
        warning = warning.or(self.mark_files(places));
        let base = session::default_output(&places.archive);
        let folder = places.folder();
        let name = base.file_name().unwrap_or_default().to_string_lossy();
        for n in 1..=1000 {
            let to = if n == 1 {
                folder.join(&*name)
            } else {
                folder.join(format!("{name} ({n})"))
            };
            if exists(&to) {
                continue;
            }
            self.given_back = Some(to.clone());
            self.save(places)?;
            match platform::rename_no_replace(&places.work, &to) {
                Ok(()) => {
                    fsutil::sync_dir(folder)?;
                    crash_point("convert-after-give-back");
                    return Ok((Some(to), warning));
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

    fn new_journal(dir: &Path) -> (Places, Journal, PathBuf) {
        let places = Places::new(&dir.join("game.tar"), &dir.join("game.zip"));
        let journal = Journal {
            kind: KIND.into(),
            version: VERSION,
            id: "0123456789abcdef0123456789abcdef".into(),
            archive: places.archive.clone(),
            out: places.out.clone(),
            level: None,
            encrypt: false,
            phase: Phase::Extracting,
            work_id: None,
            packed: None,
            given_back: None,
            mark: None,
            planned: Planned {
                len: 0,
                encrypted: false,
                names: None,
                names_auto: false,
                entries: Vec::new(),
            },
        };
        let tmp = suffixed(&places.journal, ".01234567");
        (places, journal, tmp)
    }

    #[test]
    fn creating_a_journal_leaves_an_existing_temporary_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (places, journal, tmp) = new_journal(dir.path());
        fs::write(&tmp, b"someone else's file").unwrap();

        assert!(journal.create(&places).is_err());
        assert_eq!(fs::read(&tmp).unwrap(), b"someone else's file");
        assert!(!places.journal.exists());
    }

    #[test]
    fn creating_a_journal_removes_its_temporary_file_if_the_rename_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (places, journal, tmp) = new_journal(dir.path());
        fs::write(&places.journal, b"another conversion").unwrap();

        assert!(journal.create(&places).is_err());
        assert_eq!(fs::read(&places.journal).unwrap(), b"another conversion");
        assert!(!tmp.exists());
    }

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
            ("/d/game.img.xz", "/d/game.img.zip"),
            ("/d/dump.sql.GZ", "/d/dump.sql.zip"),
            ("/d/game.img.zst.001", "/d/game.img.zip"),
            ("/d/game.tar.xz.001", "/d/game.zip"),
        ] {
            assert_eq!(default_out(Path::new(archive)), Path::new(zip), "{archive}");
        }
    }

    #[test]
    fn plan_counts_lasting_shared_archive_bytes_in_post_extraction_growth() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("game.zip");
        let mut w = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        w.start_file("a.bin", zip::write::SimpleFileOptions::default())
            .unwrap();
        std::io::Write::write_all(&mut w, &vec![7u8; 4096]).unwrap();
        w.finish().unwrap();

        let job = Job::open(&path, false, None, Default::default()).unwrap();
        let len = job.storage.original_len();
        let base = session::SpacePlan {
            free: len + 1024,
            needed: len,
            keep_free: 0,
            fits: true,
            freed: 0,
            free_after: 1024,
            keep_archive: false,
            normal_needs: len,
            in_place_needs: len,
            either: true,
            reclaims: true,
            solid_block_bound: false,
            archive_kept_whole: false,
            file_bound: None,
            in_place_estimated: false,
            shared: len,
            snapshot: 0,
            shared_bound: false,
        };
        let cloned = plan(&job, &base, Method::Store, false);
        assert_eq!(cloned.grows, len);
        assert_eq!(cloned.needed, len + cloned.pack_needs);

        let purgeable = plan(
            &job,
            &session::SpacePlan {
                snapshot: len,
                ..base
            },
            Method::Store,
            false,
        );
        assert_eq!(purgeable.grows, 0);
    }
}
