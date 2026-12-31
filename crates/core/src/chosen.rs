//! The output folders of the extractions started on this computer, the
//! default one included, kept in the person's own profile rather than next
//! to the archive. A journal next to the archive may have been put there by
//! whoever supplied the archive; this record can't have been, so a journal
//! whose folder is found in it belongs to an extraction the person started,
//! and a resume may follow it without being told again.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::archive::bound_volume::VolumeBinding;
use crate::fsutil;
use crate::platform;

#[derive(Serialize, Deserialize)]
struct Record {
    archive: PathBuf,
    output: PathBuf,
    /// The archive's path as it resolved when the run started. A later
    /// spelling must resolve to the same place; re-resolving `archive`
    /// instead would follow a folder link to wherever it points now.
    /// Records written before this have none and match by `archive`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<Vec<u8>>,
    // The names on disk are the ones 0.1.14 wrote, when only RAR sets could
    // be picked from several folders; records already saved use them.
    #[serde(default, rename = "rar_parts", skip_serializing_if = "Option::is_none")]
    volume_parts: Option<Vec<(PathBuf, u64)>>,
    #[serde(
        default,
        rename = "rar_bindings",
        skip_serializing_if = "Option::is_none"
    )]
    volume_bindings: Option<Vec<VolumeBinding>>,
    #[serde(
        default,
        rename = "kept_rar_samples",
        skip_serializing_if = "Vec::is_empty"
    )]
    kept_volume_samples: Vec<[u8; 32]>,
    #[serde(
        default,
        rename = "rar_replacements",
        skip_serializing_if = "Vec::is_empty"
    )]
    volume_replacements: Vec<(usize, PathBuf)>,
    // A restore can lose its extraction journal before its side files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    helpers: Option<[Option<platform::Identity>; 2]>,
}

/// The state folder a front end named, which wins over the system's.
static NAMED: OnceLock<PathBuf> = OnceLock::new();

/// See [`crate::session::set_state_dir`].
pub(crate) fn name_state_dir(dir: PathBuf) {
    let _ = NAMED.set(dir);
}

/// The folder records go in: the one a front end named, else the system's.
pub(crate) fn state_dir() -> Option<PathBuf> {
    NAMED.get().cloned().or_else(platform::state_dir)
}

/// `%LOCALAPPDATA%\HatchZip`, `~/Library/Application Support/HatchZip`, or
/// `$XDG_STATE_HOME/hatchzip`, which defaults to `~/.local/state/hatchzip`,
/// unless a front end named another folder.
fn dir() -> Option<PathBuf> {
    test_dir().or_else(|| Some(state_dir()?.join("outputs")))
}

// The test suites keep their records away from the person running them.
fn test_dir() -> Option<PathBuf> {
    if cfg!(test) {
        return Some(std::env::temp_dir().join("hatchzip-test-outputs"));
    }
    if cfg!(debug_assertions)
        && let Some(d) = std::env::var_os("HATCHZIP_STATE_DIR")
    {
        return Some(PathBuf::from(d));
    }
    None
}

/// One file per archive, named after its path. Two paths sharing a name
/// only cost one of them its record, since each file says whose it is.
fn hash(archive: &Path) -> u32 {
    crc32fast::hash(&platform::path_key(archive))
}

/// What builds before paths were resolved against the disk hashed, so
/// their records are still looked up and removed.
fn lexical_hash(archive: &Path) -> u32 {
    crc32fast::hash(&platform::lexical_path_key(archive))
}

fn legacy_hash(archive: &Path) -> u32 {
    crc32fast::hash(archive.as_os_str().as_encoded_bytes())
}

fn file_for(hash: u32) -> Option<PathBuf> {
    Some(dir()?.join(format!("{hash:08x}.json")))
}

fn file(archive: &Path) -> Option<PathBuf> {
    file_for(hash(archive))
}

fn read_at(file: PathBuf, archive: &Path) -> Option<(PathBuf, Record)> {
    let record: Record = serde_json::from_slice(&fs::read(&file).ok()?).ok()?;
    let found = match &record.key {
        Some(key) => *key == platform::path_key(archive),
        None => fsutil::same_path(&record.archive, archive),
    };
    found.then_some((file, record))
}

fn read(archive: &Path) -> Option<(PathBuf, Record)> {
    for key in dedup([hash(archive), lexical_hash(archive), legacy_hash(archive)]) {
        if let Some(found) = read_at(file_for(key)?, archive) {
            return Some(found);
        }
    }
    None
}

/// `keys` without repeats, in their order.
fn dedup(keys: [u32; 3]) -> Vec<u32> {
    let mut out = Vec::with_capacity(3);
    for k in keys {
        if !out.contains(&k) {
            out.push(k);
        }
    }
    out
}

/// Notes that the person chose `output` for `archive`. An extraction that
/// can't be noted is not started: nothing could tell its journal from one
/// planted next to the archive, so it could never be resumed.
pub(crate) fn remember(
    archive: &Path,
    output: &Path,
    volume_parts: Option<Vec<(PathBuf, u64)>>,
    volume_bindings: Option<&[VolumeBinding]>,
    kept_volume_samples: Vec<[u8; 32]>,
) -> Result<()> {
    let file = file(archive).ok_or_else(|| {
        anyhow!(
            "HatchZip cannot find your profile folder to record this extraction in, which it \
             needs to resume it. Nothing was modified"
        )
    })?;
    let record = Record {
        archive: archive.to_path_buf(),
        output: output.to_path_buf(),
        key: Some(platform::path_key(archive)),
        volume_parts,
        volume_bindings: volume_bindings.map(<[VolumeBinding]>::to_vec),
        kept_volume_samples,
        volume_replacements: Vec::new(),
        helpers: None,
    };
    let bytes = serde_json::to_vec(&record)?;
    let parent = file.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .map_err(anyhow::Error::from)
        .and_then(|()| fsutil::write_atomic(&file, &bytes))
        .with_context(|| {
            format!(
                "recording this extraction in {}, which HatchZip needs to resume it. Nothing \
                 was modified",
                parent.display()
            )
        })
}

pub(crate) fn chose(archive: &Path, output: &Path) -> bool {
    read(archive)
        .is_some_and(|(_, record)| record.volume_parts.is_none() && records_output(&record, output))
}

fn records_output(record: &Record, output: &Path) -> bool {
    // The profile and journal were written with the same output spelling.
    platform::lexical_path_key(&record.output) == platform::lexical_path_key(output)
}

fn volume_record(
    archive: &Path,
    output: &Path,
    parts: &[(PathBuf, u64)],
) -> Option<(PathBuf, Record)> {
    read(archive).filter(|(_, record)| {
        record.key.is_some()
            && records_output(record, output)
            && record.volume_parts.as_deref() == Some(parts)
    })
}

pub(crate) fn chose_volume_parts(archive: &Path, output: &Path, parts: &[(PathBuf, u64)]) -> bool {
    volume_record(archive, output, parts).is_some_and(|(_, r)| {
        r.volume_bindings.is_none() && r.kept_volume_samples.len() == parts.len()
    })
}

pub(crate) fn volume_bindings(
    archive: &Path,
    output: &Path,
    parts: &[(PathBuf, u64)],
) -> Option<Vec<VolumeBinding>> {
    volume_record(archive, output, parts)?
        .1
        .volume_bindings
        .filter(|ids| ids.len() == parts.len())
}

pub(crate) fn kept_volume_samples(
    archive: &Path,
    output: &Path,
    parts: &[(PathBuf, u64)],
) -> Option<Vec<[u8; 32]>> {
    volume_record(archive, output, parts)
        .map(|(_, record)| record.kept_volume_samples)
        .filter(|samples| samples.len() == parts.len())
}

pub(crate) fn volume_replacements(
    archive: &Path,
    output: &Path,
    parts: &[(PathBuf, u64)],
) -> Option<Vec<(usize, PathBuf)>> {
    volume_record(archive, output, parts).map(|(_, record)| record.volume_replacements)
}

pub(crate) fn remember_volume_replacements(
    archive: &Path,
    output: &Path,
    parts: &[(PathBuf, u64)],
    locations: &[(PathBuf, u64)],
) -> Result<()> {
    let (path, mut record) = volume_record(archive, output, parts)
        .context("HatchZip could not confirm the original selected volumes")?;
    let replacements = parts
        .iter()
        .zip(locations)
        .enumerate()
        .skip(1)
        .filter(|(_, (original, current))| original.0 != current.0)
        .map(|(i, (_, current))| (i, current.0.clone()))
        .collect();
    if record.volume_replacements != replacements {
        record.volume_replacements = replacements;
        fsutil::write_atomic(&path, &serde_json::to_vec(&record)?)
            .with_context(|| format!("recording the new volume locations in {}", path.display()))?;
    }
    Ok(())
}

pub(crate) fn remember_helpers(
    archive: &Path,
    helpers: [Option<platform::Identity>; 2],
) -> Result<()> {
    let (path, mut record) = read(archive).context("Cannot find the local restore record")?;
    record.helpers = Some(helpers);
    fsutil::write_atomic(&path, &serde_json::to_vec(&record)?)
        .with_context(|| format!("recording restore files in {}", path.display()))
}

pub(crate) fn helpers(archive: &Path) -> Option<[Option<platform::Identity>; 2]> {
    read(archive)?.1.helpers
}

pub(crate) fn forget(archive: &Path) {
    for h in dedup([hash(archive), lexical_hash(archive), legacy_hash(archive)]) {
        if let Some(file) = file_for(h)
            && let Some((path, record)) = read_at(file, archive)
        {
            MergeMember::forget(archive, &record.output);
            let _ = fs::remove_file(path);
        }
    }
}

/// A pack that removes its sources, started on this computer. Kept apart
/// from the extraction records, in a folder of its own, so that neither
/// kind ever vouches for a journal of the other.
#[derive(Serialize, Deserialize)]
struct PackRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first: Option<FirstEntry>,
    archive: PathBuf,
    source: PathBuf,
    /// The id the pack's journal holds too, so this vouches for that
    /// journal and for no other that names the same two paths.
    #[serde(default)]
    id: String,
}

fn pack_file(archive: &Path) -> Option<PathBuf> {
    Some(
        dir()?
            .join("packs")
            .join(format!("{:08x}.json", hash(archive))),
    )
}

/// Notes that the person started packing `source` into `archive` and
/// removing its files. A resume removes files, so one that can't be noted
/// is not started. The record is on disk when this returns, wherever the
/// system has a way to say so: no file is removed before it.
pub(crate) fn remember_pack(archive: &Path, source: &Path, id: &str) -> Result<()> {
    let file = pack_file(archive).ok_or_else(|| {
        anyhow!(
            "HatchZip cannot find your profile folder to record this pack in, which it needs \
             to resume it. Nothing was modified"
        )
    })?;
    let record = PackRecord {
        first: None,
        archive: archive.to_path_buf(),
        source: source.to_path_buf(),
        id: id.to_owned(),
    };
    let bytes = serde_json::to_vec(&record)?;
    let parent = file.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .map_err(anyhow::Error::from)
        .and_then(|()| fsutil::write_private(&file, &bytes))
        .and_then(|()| Ok(platform::flush_renamed(&file)?))
        .with_context(|| {
            format!(
                "recording this pack in {}, which HatchZip needs to resume it. Nothing was \
                 modified",
                parent.display()
            )
        })
}

/// A conversion can choose a new password until its first commit. Keep
/// the source digest private, bound to this pack, never beside the ZIP.
#[derive(Serialize, Deserialize)]
pub(crate) struct FirstEntry {
    pub name: String,
    pub source: [u8; 32],
    // Old records bound the entire entry and cannot identify a torn one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored: Option<[u8; 32]>,
    #[serde(default)]
    pub work: Option<platform::Identity>,
}

fn local_pack(archive: &Path, source: &Path, id: &str) -> Option<(PathBuf, PackRecord)> {
    let path = pack_file(archive)?;
    let record: PackRecord = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
    (fsutil::same_path(&record.archive, archive)
        && fsutil::same_path(&record.source, source)
        && record.id == id)
        .then_some((path, record))
}

pub(crate) fn remember_first(
    archive: &Path,
    source: &Path,
    id: &str,
    first: FirstEntry,
) -> Result<()> {
    let (path, mut record) =
        local_pack(archive, source, id).context("Cannot confirm the original pack")?;
    record.first = Some(first);
    fsutil::write_private(&path, &serde_json::to_vec(&record)?)
        .with_context(|| format!("recording the first converted entry in {}", path.display()))
}

pub(crate) fn first_entry(archive: &Path, source: &Path, id: &str) -> Option<FirstEntry> {
    local_pack(archive, source, id)?.1.first
}

/// Whether this computer recorded starting the pack of `source` into
/// `archive` whose journal holds `id`.
pub(crate) fn packing(archive: &Path, source: &Path, id: &str) -> bool {
    local_pack(archive, source, id).is_some()
}

/// The id of the pack into `archive` that this computer recorded starting
/// from `source`, if it recorded one.
pub(crate) fn pack_id(archive: &Path, source: &Path) -> Option<String> {
    pack_file(archive)
        .and_then(|f| fs::read(f).ok())
        .and_then(|b| serde_json::from_slice::<PackRecord>(&b).ok())
        .filter(|r| fsutil::same_path(&r.archive, archive) && fsutil::same_path(&r.source, source))
        .map(|r| r.id)
}

/// The folder and the id of the pack into `archive` this computer recorded,
/// whichever folder it was.
pub(crate) fn pack_record(archive: &Path) -> Option<(PathBuf, String)> {
    pack_file(archive)
        .and_then(|f| fs::read(f).ok())
        .and_then(|b| serde_json::from_slice::<PackRecord>(&b).ok())
        .filter(|r| fsutil::same_path(&r.archive, archive))
        .map(|r| (r.source, r.id))
}

/// The archives this computer recorded starting to pack `source` into.
pub(crate) fn packing_into(source: &Path) -> Vec<PathBuf> {
    let Some(records) = dir().and_then(|d| fs::read_dir(d.join("packs")).ok()) else {
        return Vec::new();
    };
    records
        .flatten()
        .filter_map(|r| fs::read(r.path()).ok())
        .filter_map(|b| serde_json::from_slice::<PackRecord>(&b).ok())
        .filter(|r| fsutil::same_path(&r.source, source))
        .map(|r| r.archive)
        .collect()
}

pub(crate) fn forget_pack(archive: &Path) {
    if let Some(file) = pack_file(archive)
        && fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice::<PackRecord>(&b).ok())
            .is_some_and(|r| fsutil::same_path(&r.archive, archive))
    {
        let _ = fs::remove_file(file);
    }
}

/// What a person who started `convert` noted: the archive, the ZIP it
/// becomes and the id its journal holds. Apart from the other two kinds, so
/// none vouches for a journal of another.
#[derive(Serialize, Deserialize)]
struct ConvertRecord {
    archive: PathBuf,
    out: PathBuf,
    id: String,
}

/// One file per conversion, named after its id, so that none is ever
/// written over another's. The id may come from a journal someone else
/// wrote, so only one of the form [`crate::pack::new_id`] makes is a name.
fn convert_file(id: &str) -> Option<PathBuf> {
    let made_here = id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit());
    made_here.then_some(())?;
    Some(dir()?.join("converts").join(format!("{id}.json")))
}

/// Notes that the person started converting `archive` into `out`. A resume
/// packs the work folder and removes its files, so one that can't be noted
/// is not started. On disk when this returns.
pub(crate) fn remember_convert(archive: &Path, out: &Path, id: &str) -> Result<()> {
    let file = convert_file(id).ok_or_else(|| {
        anyhow!(
            "HatchZip cannot find your profile folder to record this conversion in, which it \
             needs to resume it. Nothing was modified"
        )
    })?;
    let record = ConvertRecord {
        archive: archive.to_path_buf(),
        out: out.to_path_buf(),
        id: id.to_owned(),
    };
    let bytes = serde_json::to_vec(&record)?;
    let parent = file.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .map_err(anyhow::Error::from)
        .and_then(|()| fsutil::write_private(&file, &bytes))
        .and_then(|()| Ok(platform::flush_renamed(&file)?))
        .with_context(|| {
            format!(
                "recording this conversion in {}, which HatchZip needs to resume it. Nothing was \
                 modified",
                parent.display()
            )
        })
}

/// Whether this computer recorded starting the conversion of `archive`
/// into `out` whose journal holds `id`.
pub(crate) fn converting(archive: &Path, out: &Path, id: &str) -> bool {
    convert_file(id)
        .and_then(|f| fs::read(f).ok())
        .and_then(|b| serde_json::from_slice::<ConvertRecord>(&b).ok())
        .is_some_and(|r| {
            fsutil::same_path(&r.archive, archive) && fsutil::same_path(&r.out, out) && r.id == id
        })
}

pub(crate) fn forget_convert(id: &str) {
    if let Some(file) = convert_file(id) {
        let _ = fs::remove_file(file);
    }
}

#[derive(Clone, Debug)]
pub enum MergeProblem {
    Missing(PathBuf),
    Changed { archive: PathBuf, record: PathBuf },
    Damaged { archive: PathBuf, record: PathBuf },
}

impl std::fmt::Display for MergeProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(path) => write!(f, "{} is missing", path.display()),
            Self::Changed { archive, record } => write!(
                f,
                "{} does not match the merge record at {}. Put the original archive back, or move the record aside and run the same command again",
                archive.display(),
                record.display()
            ),
            Self::Damaged { archive, record } => write!(
                f,
                "the merge record for {} at {} is damaged. To continue, restore the record from a backup, or move the record aside and run the same command again",
                archive.display(),
                record.display()
            ),
        }
    }
}

impl std::error::Error for MergeProblem {}

/// Each unstarted archive in a merge has its own profile record.
/// This profile record only enables comparison for the same input and explicit
/// output. It never supplies a destination or grants permission to overwrite.
#[derive(Serialize, Deserialize, PartialEq)]
pub(crate) struct MergeMember {
    archive: Vec<u8>,
    output: Vec<u8>,
    identity: platform::Identity,
    sample: [u8; 32],
}

impl MergeMember {
    pub fn new(archive: &Path, output: &Path) -> Result<Self> {
        let file = match platform::open_read_no_follow(archive) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(MergeProblem::Missing(archive.to_owned()).into());
            }
            Err(e) => return Err(e).with_context(|| format!("opening {}", archive.display())),
        };
        let identity = platform::file_identity(&file)
            .with_context(|| format!("identifying {}", archive.display()))?;
        let sample = crate::archive::bound_volume::kept_sample(&file, identity.size)
            .with_context(|| format!("reading {}", archive.display()))?;
        Ok(Self {
            archive: platform::path_key(archive),
            output: platform::path_key(output),
            identity,
            sample,
        })
    }

    fn path(archive: &[u8]) -> Option<PathBuf> {
        let hash = crc32fast::hash(archive);
        let root = test_dir().or_else(state_dir)?;
        Some(root.join("merge-tails").join(format!("{hash:08x}.json")))
    }

    pub fn remember(&self) -> Result<()> {
        let Some(path) = Self::path(&self.archive) else {
            return Ok(());
        };
        fs::create_dir_all(path.parent().unwrap())
            .with_context(|| format!("creating the merge record folder for {}", path.display()))?;
        fsutil::write_atomic(&path, &serde_json::to_vec(self)?)
            .with_context(|| format!("saving the merge record at {}", path.display()))
    }

    pub fn matches(&self, archive: &Path) -> Result<bool> {
        let Some(path) = Self::path(&self.archive) else {
            return Ok(false);
        };
        let bytes =
            match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e).with_context(|| {
                    format!(
                        "cannot read the merge record at {}. Check its permissions and try again",
                        path.display()
                    )
                }),
            };
        let saved: Self =
            serde_json::from_slice(&bytes).with_context(|| MergeProblem::Damaged {
                archive: archive.to_owned(),
                record: path.clone(),
            })?;
        if saved.archive != self.archive || saved.output != self.output {
            return Ok(false);
        }
        // Finder tags, permission changes and moving the original back can
        // all change timestamps without changing the file or its contents.
        if saved.identity.volume != self.identity.volume
            || saved.identity.file != self.identity.file
            || saved.identity.size != self.identity.size
            || saved.sample != self.sample
        {
            return Err(MergeProblem::Changed {
                archive: archive.to_owned(),
                record: path,
            }
            .into());
        }
        Ok(true)
    }

    /// A resumed archive may already be gone. Match the completed paths,
    /// since the original file length and timestamps change during extraction.
    fn forget(archive: &Path, output: &Path) {
        let key = platform::path_key(archive);
        if let Some(path) = Self::path(&key)
            && let Ok(bytes) = fs::read(&path)
            && let Ok(saved) = serde_json::from_slice::<Self>(&bytes)
            && saved.archive == key
            && saved.output == platform::path_key(output)
        {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_named_state_folder_wins_over_the_systems() {
        let named = std::env::temp_dir().join("hatchzip-test-named-state");
        name_state_dir(named.clone());
        assert_eq!(state_dir(), Some(named));
        assert!(crate::session::has_state_dir());
    }

    #[test]
    fn a_pack_record_vouches_for_no_extraction() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("site.zip");
        let source = tmp.path().join("site");
        remember_pack(&archive, &source, "one").unwrap();
        assert!(packing(&archive, &source, "one"));
        assert_eq!(packing_into(&source), std::slice::from_ref(&archive));
        assert!(!packing(&archive, &tmp.path().join("other"), "one"));
        assert!(!packing(&tmp.path().join("other.zip"), &source, "one"));
        // Nor for another pack of the same folder into the same archive.
        assert!(!packing(&archive, &source, "two"));
        assert!(!packing(&archive, &source, ""));
        assert_eq!(pack_id(&archive, &source).as_deref(), Some("one"));
        // The folder being packed is no output of an extraction.
        assert!(!chose(&archive, &source));
        remember(&archive, &source, None, None, Vec::new()).unwrap();
        forget(&archive);
        assert!(packing(&archive, &source, "one"));
        forget_pack(&archive);
        assert!(!packing(&archive, &source, "one"));
    }

    /// A paused run on selected volumes resumes across the rename of these
    /// fields: the record and journal 0.1.14 wrote, spelled out here as it
    /// wrote them, still load, and a record written now has the same names.
    #[cfg(feature = "rar")]
    #[test]
    fn selected_volume_records_keep_their_names_on_disk() {
        use crate::journal::{Journal, Paths};
        use serde_json::json;

        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("game.part1.rar");
        let (other, moved) = (tmp.path().join("other"), tmp.path().join("moved"));
        fs::create_dir(&other).unwrap();
        fs::create_dir(&moved).unwrap();
        let output = tmp.path().join("out");
        let parts = vec![(archive.clone(), 5), (other.join("game.part2.rar"), 5)];
        for (part, _) in &parts {
            fs::write(part, b"input").unwrap();
        }
        fs::write(moved.join("game.part2.rar"), b"input").unwrap();
        let files: Vec<_> = parts
            .iter()
            .map(|(path, _)| fs::File::open(path).unwrap())
            .collect();
        let bindings: Vec<_> = files
            .iter()
            .map(|file| VolumeBinding::capture(file).unwrap())
            .collect();
        let samples: Vec<_> = files
            .iter()
            .map(|file| crate::archive::bound_volume::kept_sample(file, 5).unwrap())
            .collect();
        let paths = Paths::for_archive(&archive);
        fs::write(&paths.tail, []).unwrap();
        let record_file = file(&archive).unwrap();
        fs::create_dir_all(record_file.parent().unwrap()).unwrap();

        for (version, keep) in [(12, true), (13, false)] {
            let mut record = json!({
                "archive": &archive,
                "output": &output,
                "key": platform::path_key(&archive),
                "rar_parts": &parts,
                "rar_replacements": [[1, moved.join("game.part2.rar")]],
            });
            if keep {
                record["kept_rar_samples"] = json!(samples);
            } else {
                record["rar_bindings"] = json!(bindings);
            }
            fs::write(&record_file, serde_json::to_vec(&record).unwrap()).unwrap();
            let journal = json!({
                "version": version,
                "format": crate::archive::RAR,
                "parts": &parts,
                "tail_start": 10,
                "tail_crc": crc32fast::hash(&[]),
                "output": &output,
                "total_size": 0,
                "committed_len": 10,
                "links": [],
                "keep": keep,
            });
            fs::write(&paths.journal, serde_json::to_vec(&journal).unwrap()).unwrap();

            let (journal, _) = Journal::load(&paths).unwrap();
            assert_eq!(journal.version, version);
            assert_eq!(
                journal.active_parts(),
                [parts[0].clone(), (moved.join("game.part2.rar"), 5)]
            );
            assert!(journal.chosen_volumes(&archive));
            if keep {
                assert_eq!(journal.kept_volume_samples().unwrap(), samples);
            } else {
                assert!(journal.volume_bindings().unwrap() == Some(bindings.clone()));
            }

            remember(
                &archive,
                &output,
                Some(parts.clone()),
                (!keep).then_some(bindings.as_slice()),
                if keep { samples.clone() } else { Vec::new() },
            )
            .unwrap();
            remember_volume_replacements(&archive, &output, &parts, journal.active_parts())
                .unwrap();
            let written: serde_json::Value =
                serde_json::from_slice(&fs::read(&record_file).unwrap()).unwrap();
            let mut names: Vec<_> = written.as_object().unwrap().keys().cloned().collect();
            names.sort();
            let saved = if keep {
                "kept_rar_samples"
            } else {
                "rar_bindings"
            };
            let mut expected = vec![
                "archive",
                "key",
                "output",
                "rar_parts",
                "rar_replacements",
                saved,
            ];
            expected.sort();
            assert_eq!(names, expected);
            assert_eq!(written, record);
        }
        forget(&archive);
    }

    /// A run started through a folder link belongs to the archive the link
    /// led to then. Once the link points elsewhere, the record no longer
    /// matches that spelling, even when it is the file looked at.
    #[cfg(unix)]
    #[test]
    fn a_record_stays_with_the_archive_a_folder_link_led_to() {
        let tmp = tempfile::tempdir().unwrap();
        for d in ["a", "b"] {
            fs::create_dir(tmp.path().join(d)).unwrap();
            fs::write(tmp.path().join(d).join("game.zip"), b"zip").unwrap();
        }
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(tmp.path().join("a"), &link).unwrap();
        let archive = link.join("game.zip");
        let output = tmp.path().join("out");
        remember(&archive, &output, None, None, Vec::new()).unwrap();
        let record = file(&archive).unwrap();
        assert!(chose(&archive, &output));
        assert!(chose(&tmp.path().join("a").join("game.zip"), &output));

        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("b"), &link).unwrap();
        assert!(read_at(record.clone(), &archive).is_none());
        assert!(!chose(&archive, &output));
        assert!(read_at(record, &tmp.path().join("a").join("game.zip")).is_some());
        forget(&tmp.path().join("a").join("game.zip"));
    }

    #[test]
    fn chosen_record_follows_folder_case_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("MixedCase.zip");
        let output = tmp.path().join("OutDir");
        let alt_archive = tmp.path().join("mixedcase.zip");
        let alt_output = tmp.path().join("outdir");

        if platform::ignores_case(tmp.path()) {
            remember(&archive, &output, None, None, Vec::new()).unwrap();
            assert!(chose(&archive, &output));
            assert!(chose(&alt_archive, &alt_output));
            forget(&alt_archive);
            assert!(!chose(&archive, &output));

            // Legacy 0.1.11/0.1.12 records were hashed from raw path bytes.
            let legacy_file = file_for(legacy_hash(&archive)).unwrap();
            assert_ne!(legacy_file, file(&archive).unwrap());
            let parent = legacy_file.parent().unwrap();
            fs::create_dir_all(parent).unwrap();
            let bytes = serde_json::to_vec(&Record {
                archive: archive.clone(),
                output: output.clone(),
                key: None,
                volume_parts: None,
                volume_bindings: None,
                kept_volume_samples: Vec::new(),
                volume_replacements: Vec::new(),
                helpers: None,
            })
            .unwrap();
            fs::write(&legacy_file, bytes).unwrap();

            assert!(chose(&archive, &output));
            forget(&archive);
            assert!(!legacy_file.exists());
        } else {
            remember(&archive, &output, None, None, Vec::new()).unwrap();
            assert!(chose(&archive, &output));
            assert!(!chose(&alt_archive, &output));
            assert!(!chose(&archive, &alt_output));

            remember(&alt_archive, &alt_output, None, None, Vec::new()).unwrap();
            assert!(chose(&archive, &output));
            assert!(chose(&alt_archive, &alt_output));

            forget(&alt_archive);
            assert!(chose(&archive, &output));
            assert!(!chose(&alt_archive, &alt_output));
            forget(&archive);
            assert!(!chose(&archive, &output));
        }
    }

    #[test]
    fn forget_removes_a_chosen_output() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("photos.zip");
        let output = tmp.path().join("photos");
        remember(&archive, &output, None, None, Vec::new()).unwrap();
        let record = file(&archive).unwrap();
        assert!(chose(&archive, &output));
        assert!(record.exists());

        forget(&archive);
        assert!(!chose(&archive, &output));
        assert!(!record.exists());
        // Forgetting again, with nothing left, is harmless.
        forget(&archive);
        assert!(!chose(&archive, &output));
    }

    #[test]
    fn forget_drops_the_volume_bindings_with_the_record() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("set.part1.rar");
        let second = tmp.path().join("set.part2.rar");
        let output = tmp.path().join("set");
        let parts = vec![(archive.clone(), 5), (second.clone(), 5)];
        for (part, _) in &parts {
            fs::write(part, b"input").unwrap();
        }
        let bindings: Vec<_> = parts
            .iter()
            .map(|(path, _)| VolumeBinding::capture(&fs::File::open(path).unwrap()).unwrap())
            .collect();
        remember(
            &archive,
            &output,
            Some(parts.clone()),
            Some(&bindings),
            Vec::new(),
        )
        .unwrap();
        assert!(volume_bindings(&archive, &output, &parts) == Some(bindings));
        assert_eq!(
            volume_replacements(&archive, &output, &parts),
            Some(Vec::new())
        );
        // A record of selected volumes never vouches for a plain run.
        assert!(!chose(&archive, &output));

        forget(&archive);
        assert!(volume_bindings(&archive, &output, &parts).is_none());
        assert!(volume_replacements(&archive, &output, &parts).is_none());
        assert!(!chose_volume_parts(&archive, &output, &parts));
        assert!(!file(&archive).unwrap().exists());
    }

    #[test]
    fn forget_pack_clears_the_pack_record() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("backup.zip");
        let source = tmp.path().join("backup");
        remember_pack(&archive, &source, "id-1").unwrap();
        assert_eq!(pack_id(&archive, &source).as_deref(), Some("id-1"));
        assert_eq!(pack_record(&archive), Some((source.clone(), "id-1".into())));

        forget_pack(&archive);
        assert!(pack_id(&archive, &source).is_none());
        assert!(!packing(&archive, &source, "id-1"));
        assert!(pack_record(&archive).is_none());
        assert!(packing_into(&source).is_empty());
        assert!(!pack_file(&archive).unwrap().exists());
        // Forgetting again, with nothing left, is harmless.
        forget_pack(&archive);
    }

    #[test]
    fn forget_pack_leaves_other_archives_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a.zip"), tmp.path().join("b.zip"));
        let source = tmp.path().join("src");
        remember_pack(&a, &source, "a").unwrap();
        remember_pack(&b, &source, "b").unwrap();
        // Nor does an extraction record of the same archive touch it.
        remember(&a, &source, None, None, Vec::new()).unwrap();
        forget(&a);
        assert!(packing(&a, &source, "a"));

        forget_pack(&a);
        assert!(!packing(&a, &source, "a"));
        assert!(packing(&b, &source, "b"));
        assert_eq!(packing_into(&source), std::slice::from_ref(&b));
        forget_pack(&b);
    }

    #[test]
    fn packing_into_lists_only_that_sources_archives() {
        let tmp = tempfile::tempdir().unwrap();
        let (photos, music) = (tmp.path().join("photos"), tmp.path().join("music"));
        let one = tmp.path().join("photos-1.zip");
        let two = tmp.path().join("photos-2.7z");
        let tunes = tmp.path().join("music.zip");
        remember_pack(&one, &photos, "1").unwrap();
        remember_pack(&two, &photos, "2").unwrap();
        remember_pack(&tunes, &music, "3").unwrap();

        // Records of other tests share the folder, but name other sources.
        let mut found = packing_into(&photos);
        found.sort();
        let mut want = vec![one.clone(), two.clone()];
        want.sort();
        assert_eq!(found, want);
        assert_eq!(packing_into(&music), std::slice::from_ref(&tunes));
        assert!(packing_into(&tmp.path().join("nothing")).is_empty());

        for archive in [&one, &two, &tunes] {
            forget_pack(archive);
        }
        assert!(packing_into(&photos).is_empty());
    }
}
