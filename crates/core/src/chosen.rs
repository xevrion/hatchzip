//! The output folders of the extractions started on this computer, the
//! default one included, kept in the person's own profile rather than next
//! to the archive. A journal next to the archive may have been put there by
//! whoever supplied the archive; this record can't have been, so a journal
//! whose folder is found in it belongs to an extraction the person started,
//! and a resume may follow it without being told again.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::archive::bound_volume::VolumeBinding;
use crate::fsutil;
use crate::platform;

#[derive(Serialize, Deserialize)]
struct Record {
    archive: PathBuf,
    output: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rar_parts: Option<Vec<(PathBuf, u64)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rar_bindings: Option<Vec<VolumeBinding>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    kept_rar_samples: Vec<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rar_replacements: Vec<(usize, PathBuf)>,
}

/// `%LOCALAPPDATA%\HatchZip`, `~/Library/Application Support/HatchZip`, or
/// `$XDG_STATE_HOME/hatchzip`, which defaults to `~/.local/state/hatchzip`.
fn dir() -> Option<PathBuf> {
    // The test suites keep their records away from the person running them.
    if cfg!(test) {
        return Some(std::env::temp_dir().join("hatchzip-test-outputs"));
    }
    if cfg!(debug_assertions)
        && let Some(d) = std::env::var_os("HATCHZIP_STATE_DIR")
    {
        return Some(PathBuf::from(d));
    }
    Some(platform::state_dir()?.join("outputs"))
}

/// One file per archive, named after its path. Two paths sharing a name
/// only cost one of them its record, since each file says whose it is.
fn hash(archive: &Path) -> u32 {
    crc32fast::hash(&platform::path_key(archive))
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
    fsutil::same_path(&record.archive, archive).then_some((file, record))
}

fn read(archive: &Path) -> Option<(PathBuf, Record)> {
    let primary = hash(archive);
    if let Some(found) = read_at(file_for(primary)?, archive) {
        return Some(found);
    }
    let legacy = legacy_hash(archive);
    if legacy != primary {
        return read_at(file_for(legacy)?, archive);
    }
    None
}

/// Notes that the person chose `output` for `archive`. An extraction that
/// can't be noted is not started: nothing could tell its journal from one
/// planted next to the archive, so it could never be resumed.
pub(crate) fn remember(
    archive: &Path,
    output: &Path,
    rar_parts: Option<Vec<(PathBuf, u64)>>,
    rar_bindings: Option<&[VolumeBinding]>,
    kept_rar_samples: Vec<[u8; 32]>,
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
        rar_parts,
        rar_bindings: rar_bindings.map(<[VolumeBinding]>::to_vec),
        kept_rar_samples,
        rar_replacements: Vec::new(),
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
        .is_some_and(|(_, r)| r.rar_parts.is_none() && fsutil::same_path(&r.output, output))
}

fn rar_record(
    archive: &Path,
    output: &Path,
    parts: &[(PathBuf, u64)],
) -> Option<(PathBuf, Record)> {
    read(archive).filter(|(_, record)| {
        fsutil::same_path(&record.output, output) && record.rar_parts.as_deref() == Some(parts)
    })
}

pub(crate) fn chose_rar_parts(archive: &Path, output: &Path, parts: &[(PathBuf, u64)]) -> bool {
    rar_record(archive, output, parts).is_some_and(|(_, r)| r.rar_bindings.is_none())
}

pub(crate) fn rar_bindings(
    archive: &Path,
    output: &Path,
    parts: &[(PathBuf, u64)],
) -> Option<Vec<VolumeBinding>> {
    rar_record(archive, output, parts)?
        .1
        .rar_bindings
        .filter(|ids| ids.len() == parts.len())
}

#[cfg(feature = "rar")]
pub(crate) fn kept_rar_samples(
    archive: &Path,
    output: &Path,
    parts: &[(PathBuf, u64)],
) -> Option<Vec<[u8; 32]>> {
    rar_record(archive, output, parts)
        .map(|(_, record)| record.kept_rar_samples)
        .filter(|samples| samples.len() == parts.len())
}

pub(crate) fn rar_replacements(
    archive: &Path,
    output: &Path,
    parts: &[(PathBuf, u64)],
) -> Option<Vec<(usize, PathBuf)>> {
    let (_, record) = rar_record(archive, output, parts)?;
    if !record.rar_replacements.is_empty()
        && record.rar_bindings.is_none()
        && record.kept_rar_samples.len() != parts.len()
    {
        return None;
    }
    Some(record.rar_replacements)
}

#[cfg(feature = "rar")]
pub(crate) fn remember_rar_replacements(
    archive: &Path,
    output: &Path,
    parts: &[(PathBuf, u64)],
    locations: &[(PathBuf, u64)],
) -> Result<()> {
    let (path, mut record) = rar_record(archive, output, parts)
        .context("HatchZip could not confirm the original selected RAR volumes")?;
    let replacements = parts
        .iter()
        .zip(locations)
        .enumerate()
        .filter(|(_, (original, current))| original.0 != current.0)
        .map(|(i, (_, current))| (i, current.0.clone()))
        .collect();
    if record.rar_replacements != replacements {
        record.rar_replacements = replacements;
        fsutil::write_atomic(&path, &serde_json::to_vec(&record)?).with_context(|| {
            format!(
                "recording the new RAR volume locations in {}",
                path.display()
            )
        })?;
    }
    Ok(())
}

pub(crate) fn forget(archive: &Path) {
    let primary = hash(archive);
    let legacy = legacy_hash(archive);
    for h in [Some(primary), (legacy != primary).then_some(legacy)]
        .into_iter()
        .flatten()
    {
        if let Some(file) = file_for(h)
            && let Some((path, _)) = read_at(file, archive)
        {
            let _ = fs::remove_file(path);
        }
    }
}

/// A pack that removes its sources, started on this computer. Kept apart
/// from the extraction records, in a folder of its own, so that neither
/// kind ever vouches for a journal of the other.
#[derive(Serialize, Deserialize)]
struct PackRecord {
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
        archive: archive.to_path_buf(),
        source: source.to_path_buf(),
        id: id.to_owned(),
    };
    let bytes = serde_json::to_vec(&record)?;
    let parent = file.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .map_err(anyhow::Error::from)
        .and_then(|()| fsutil::write_atomic(&file, &bytes))
        .and_then(|()| Ok(platform::flush_renamed(&file)?))
        .with_context(|| {
            format!(
                "recording this pack in {}, which HatchZip needs to resume it. Nothing was \
                 modified",
                parent.display()
            )
        })
}

/// Whether this computer recorded starting the pack of `source` into
/// `archive` whose journal holds `id`.
pub(crate) fn packing(archive: &Path, source: &Path, id: &str) -> bool {
    pack_file(archive)
        .and_then(|f| fs::read(f).ok())
        .and_then(|b| serde_json::from_slice::<PackRecord>(&b).ok())
        .is_some_and(|r| {
            fsutil::same_path(&r.archive, archive)
                && fsutil::same_path(&r.source, source)
                && r.id == id
        })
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

#[cfg(test)]
mod tests {
    use super::*;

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
                rar_parts: None,
                rar_bindings: None,
                kept_rar_samples: Vec::new(),
                rar_replacements: Vec::new(),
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
}
