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

use crate::fsutil;
use crate::platform;

#[derive(Serialize, Deserialize)]
struct Record {
    archive: PathBuf,
    output: PathBuf,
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
    fsutil::same_path(&record.archive, archive).then_some((file, record))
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
pub(crate) fn remember(archive: &Path, output: &Path) -> Result<()> {
    let file = file(archive).ok_or_else(|| {
        anyhow!(
            "HatchZip cannot find your profile folder to record this extraction in, which it \
             needs to resume it. Nothing was modified"
        )
    })?;
    let record = Record {
        archive: archive.to_path_buf(),
        output: output.to_path_buf(),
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
    read(archive).is_some_and(|(_, r)| {
        // The record and the journal come from the same run, so their
        // spellings agree; resolving here would let another spelling of the
        // folder pass for the one that run chose.
        platform::lexical_path_key(&r.output) == platform::lexical_path_key(output)
    })
}

pub(crate) fn forget(archive: &Path) {
    for h in dedup([hash(archive), lexical_hash(archive), legacy_hash(archive)]) {
        if let Some(file) = file_for(h)
            && let Some((path, _)) = read_at(file, archive)
        {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chosen_record_follows_folder_case_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("MixedCase.zip");
        let output = tmp.path().join("OutDir");
        let alt_archive = tmp.path().join("mixedcase.zip");
        let alt_output = tmp.path().join("outdir");

        if platform::ignores_case(tmp.path()) {
            remember(&archive, &output).unwrap();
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
            })
            .unwrap();
            fs::write(&legacy_file, bytes).unwrap();

            assert!(chose(&archive, &output));
            forget(&archive);
            assert!(!legacy_file.exists());
        } else {
            remember(&archive, &output).unwrap();
            assert!(chose(&archive, &output));
            assert!(!chose(&alt_archive, &output));
            assert!(!chose(&archive, &alt_output));

            remember(&alt_archive, &alt_output).unwrap();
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
