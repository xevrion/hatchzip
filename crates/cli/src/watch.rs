//! Poll just the download folder. A timer and a long-running watcher use
//! the same observations, including the time a set last changed.
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use hatchzip_core::archive::{self, Kind, PasswordNeeded, WrongPassword, storage};
use hatchzip_core::extracted::DOWNLOAD_SUFFIXES;
use hatchzip_core::session::{self, State};
use serde::{Deserialize, Serialize};

use crate::cli::{EXIT_FAILURE, EXIT_PAUSED, Secret, Watch};
use crate::{Ended, Options};

static QUIT: AtomicBool = AtomicBool::new(false);
const STATE: &str = ".hatchzip-watch.json";
const LOG: &str = ".hatchzip-watch.jsonl";

const LIMIT: u64 = 8 * 1024 * 1024;
type Stamp = BTreeMap<String, hatchzip_core::FileIdentity>;
type Records = BTreeMap<String, Record>;

#[derive(Serialize, Deserialize)]
struct Record {
    parts: Stamp,
    status: Status,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Waiting(SystemTime),
    Incomplete,
    Running {
        id: String,
        files: usize,
        bytes: u64,
    },
    Done,
    Failed(String),
}

fn save(dir: &Path, records: &Records) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut tmp, records)?;
    anyhow::ensure!(
        tmp.as_file().metadata()?.len() <= LIMIT,
        "watch state too large. Use a smaller download folder"
    );
    tmp.as_file().sync_all()?;
    tmp.persist(dir.join(STATE))?;
    hatchzip_core::sync_dir(dir)?;
    Ok(())
}

fn load(dir: &Path) -> Result<Records> {
    let path = dir.join(STATE);
    let read = || -> Result<Records> {
        let file = match hatchzip_core::open_read_no_follow(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Records::new()),
            other => other?,
        };
        let mut data = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut data)?;
        anyhow::ensure!(data.len() as u64 <= LIMIT, "state file too large");
        Ok(serde_json::from_slice(&data)?)
    };
    match read() {
        Ok(records) => Ok(records),
        Err(e) => {
            let backup = tempfile::Builder::new()
                .prefix(".hatchzip-invalid-")
                .tempdir_in(dir)?
                .keep()
                .join(STATE);
            fs::rename(&path, &backup).context("setting aside invalid watch state")?;
            eprintln!(
                "warning: moved invalid watch state to {} ({e:#}). Starting fresh",
                backup.display()
            );
            Ok(Records::new())
        }
    }
}

fn temporary(name: &str) -> Option<&str> {
    name.match_indices('.')
        .find_map(|(at, _)| {
            let suffix = name[at + 1..].split('.').next()?;
            ["part", "crdownload", "!qb", "tmp"]
                .iter()
                .any(|x| suffix.eq_ignore_ascii_case(x))
                .then_some(&name[..at])
        })
        .or_else(|| {
            // A downloader's record beside a file that already has its name,
            // and even its full length, as "game.zip.aria2" is. Only beside
            // an archive: "main.st" says nothing about "main.zip".
            DOWNLOAD_SUFFIXES.iter().find_map(|suffix| {
                let at = name.len().checked_sub(suffix.len())?;
                if !name.get(at..)?.eq_ignore_ascii_case(suffix) {
                    return None;
                }
                let stem = &name[..at];
                let path = Path::new(stem);
                (archive::named_format(path).is_some() || storage::names_a_volume(path))
                    .then_some(stem)
            })
        })
}

#[derive(Default)]
struct Scan {
    sets: BTreeMap<String, Stamp>,
    blocked: HashSet<String>,
}

impl Scan {
    fn read(dir: &Path) -> Result<Self> {
        let mut scan = Self::default();
        let fold = !session::case_sensitive(dir);
        let set_key = |s: &str| {
            if fold { s.to_lowercase() } else { s.to_owned() }
        };
        let mut entries = Vec::new();
        let mut sorted_names = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            sorted_names.push(name.clone());
            entries.push((entry, name));
        }
        sorted_names.sort();
        let mut groups: BTreeMap<String, (String, Stamp)> = BTreeMap::new();
        for (entry, name) in entries {
            let path = entry.path();
            // A name that ends as an archive is a download's own, even with
            // "Part" or "tmp" in its title, as in "Movie.Part.1.zip".
            if archive::named_format(&path).is_none()
                && let Some(stem) = temporary(&name)
            {
                scan.blocked.insert(stem.to_lowercase());
                scan.blocked.insert(
                    session::default_output(Path::new(stem))
                        .to_string_lossy()
                        .to_lowercase(),
                );
                continue;
            }
            if name.starts_with("._")
                || (archive::named_format(&path).is_none() && !storage::names_a_volume(&path))
            {
                continue;
            }
            let first = storage::first_volume_in_dir(&path, fold, &sorted_names);
            if archive::named_format(&first).is_none() && !storage::is_split_zip(&first) {
                continue;
            }
            let first_name = first.file_name().unwrap().to_string_lossy().into_owned();
            let group = set_key(&first_name);
            let Ok(meta) = entry.metadata() else {
                scan.blocked.insert(first_name.to_lowercase());
                continue;
            };
            if !meta.is_file() {
                scan.blocked.insert(first_name.to_lowercase());
                continue;
            }
            let Ok(mut id) = hatchzip_core::meta_identity(&path, &meta) else {
                scan.blocked.insert(first_name.to_lowercase());
                continue;
            };
            // Attribute-only changes do not make a failed download new.
            id.ctime = (0, 0);
            let (primary, parts) = groups
                .entry(group.clone())
                .or_insert_with(|| (first_name, Stamp::new()));
            if set_key(&name) == group {
                *primary = name.clone();
            }
            parts.insert(name, id);
        }
        for (_, (primary, parts)) in groups {
            scan.sets.insert(primary, parts);
        }
        Ok(scan)
    }

    fn available(&self, name: &str, parts: &Stamp) -> bool {
        !self.blocked.contains(
            &session::default_output(Path::new(name))
                .to_string_lossy()
                .to_lowercase(),
        ) && !parts
            .keys()
            .any(|p| self.blocked.contains(&p.to_lowercase()))
    }
}

pub fn run(mut args: Watch) -> Result<u8> {
    args.folder = std::path::absolute(&args.folder)?;
    let dir = &args.folder;
    let mut secret = Secret {
        password: args
            .password_file
            .as_deref()
            .map(session::password_from_file)
            .transpose()?,
        saved_passwords: args.saved_passwords,
        // Use the noninteractive password path without ever calling resolve,
        // which also reads stdin and HATCHZIP_PASSWORD.
        password_stdin: true,
        ..Default::default()
    };
    crate::load_saved(&mut secret)?;
    let log = hatchzip_core::open_receipts(&dir.join(LOG))
        .with_context(|| format!("opening {LOG} in {}", dir.display()))?;
    let records = load(dir).context("reading watch state")?;
    // The extractor has its own STOP flag. Let the active archive finish.
    let thread = std::thread::current();
    ctrlc::set_handler(move || {
        QUIT.store(true, Ordering::Relaxed);
        thread.unpark();
    })
    .context("installing Ctrl+C handler")?;
    let mut watcher = Watcher {
        args,
        secret,
        log,
        records,
        dirty: false,
    };
    loop {
        let failed = watcher.poll()?;
        if QUIT.load(Ordering::Relaxed) {
            return Ok(EXIT_PAUSED);
        }
        if watcher.args.once {
            return Ok(if failed { EXIT_FAILURE } else { 0 });
        }
        std::thread::park_timeout(Duration::from_secs(2));
    }
}

struct Watcher {
    args: Watch,
    secret: Secret,
    log: File,
    records: Records,
    dirty: bool,
}

impl Watcher {
    fn poll(&mut self) -> Result<bool> {
        let dir = &self.args.folder;
        let mut scan = Scan::read(dir).with_context(|| format!("scanning {}", dir.display()))?;
        // The receipt lock excludes another watcher. Any Running record
        // came from an interrupted process, even if no archive remains.
        let mut failed = self.resolve_interrupted(&scan)?;
        // Receipts keep the history once a download disappears.
        let before = self.records.len();
        self.records.retain(|name, _| scan.sets.contains_key(name));
        self.dirty = self.records.len() != before;
        for (name, parts) in std::mem::take(&mut scan.sets) {
            if QUIT.load(Ordering::Relaxed) {
                break;
            }
            if !scan.available(&name, &parts) {
                if matches!(
                    self.records.get(&name).map(|r| &r.status),
                    Some(Status::Waiting(_))
                ) {
                    self.records.remove(&name);
                    self.dirty = true;
                }
                continue;
            }
            failed |= self.process(name, parts)?;
        }
        if self.dirty {
            self.flush()?;
        }
        Ok(failed)
    }

    fn resolve_interrupted(&mut self, scan: &Scan) -> Result<bool> {
        let mut failures = Vec::new();
        for (name, record) in &self.records {
            let Status::Running { files, bytes, .. } = record.status else {
                continue;
            };
            let reason = match scan.sets.get(name) {
                None => {
                    "the archive is missing. Check the output and put the original download back before continuing with hatchzip extract --keep-archive"
                }
                Some(parts) if parts != &record.parts => {
                    "the download changed. Leave the old progress files with the original archive and rename the new download before extracting it"
                }
                Some(_) => {
                    let paths = session::locate(&self.args.folder.join(name))?.1;
                    let regular =
                        |path: &Path| fs::symlink_metadata(path).is_ok_and(|m| m.is_file());
                    if !regular(&paths.journal) {
                        "the extraction journal is missing or unreadable. Check the output before retrying with hatchzip extract --keep-archive in a separate folder"
                    } else if !regular(&paths.tail) {
                        "the saved tail is missing or unreadable. Restore the matching progress files before retrying with hatchzip extract --keep-archive"
                    } else {
                        continue;
                    }
                }
            };
            failures.push((name.clone(), files, bytes, reason));
        }
        for (name, files, bytes, reason) in &failures {
            // Leave the failed stamp on the old file. Once the old progress
            // files are out of the way a replacement settles independently.
            self.finish(
                name,
                *files,
                *bytes,
                Duration::ZERO,
                Err(anyhow::anyhow!("cannot resume watch job because {reason}")),
            )?;
        }
        Ok(!failures.is_empty())
    }

    fn flush(&mut self) -> Result<()> {
        save(&self.args.folder, &self.records).context("saving watch state")?;
        self.dirty = false;
        Ok(())
    }

    fn settled(&mut self, name: &str, parts: &Stamp) -> bool {
        let since = match self
            .records
            .get(name)
            .filter(|r| &r.parts == parts)
            .map(|r| &r.status)
        {
            Some(Status::Waiting(t)) => *t,
            None => {
                let now = SystemTime::now();
                self.records.insert(
                    name.to_owned(),
                    Record {
                        parts: parts.clone(),
                        status: Status::Waiting(now),
                    },
                );
                self.dirty = true;
                now
            }
            _ => return false,
        };
        since.elapsed().unwrap_or_default().as_secs() >= self.args.settle
    }

    /// Return true only for a new failure. A stopped download, a busy
    /// writer or a set waiting for its last volume can wait for another scan.
    fn process(&mut self, name: String, parts: Stamp) -> Result<bool> {
        let archive = self.args.folder.join(&name);
        let paths = session::locate(&archive)?.1;
        let running = self.records.get(&name).filter(|r| r.parts == parts);
        let resume = match running.map(|r| &r.status) {
            Some(Status::Running { id, files, bytes }) if paths.exists() => {
                Some((id.clone(), *files, *bytes))
            }
            _ => None,
        };
        if resume.is_none()
            && (!parts.contains_key(&name) || paths.any_exist() || !self.settled(&name, &parts))
        {
            return Ok(false);
        }
        let ready = parts.iter().try_fold(true, |ready, (p, id)| {
            anyhow::ensure!(
                id.file != 0,
                "the filesystem provides no stable identity for {p}"
            );
            hatchzip_core::available_for_reading(&self.args.folder.join(p))
                .with_context(|| format!("checking {p} for writers"))
                .map(|ok| ready && ok)
        });
        if matches!(ready, Ok(false)) {
            return Ok(false);
        }
        let id = match &resume {
            Some((id, ..)) => id.clone(),
            None => tempfile::NamedTempFile::new_in(&self.args.folder)?
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        };
        let watch = Arc::new(storage::Watch {
            id: id.clone(),
            resume: resume.is_some(),
            parts: parts
                .iter()
                .map(|(p, stamp)| (self.args.folder.join(p), *stamp))
                .collect(),
        });
        let start = Instant::now();
        let mut output = session::default_output(&archive);
        if let Some(parent) = &self.args.output {
            output = parent.join(output.file_name().unwrap());
        }
        let totals = ready.and_then(|_| match &resume {
            Some((_, files, bytes)) => Ok(Some((*files, *bytes))),
            None => inspect(&archive, &output, &parts, &self.secret, watch.clone()),
        });
        let (files, bytes) = match &totals {
            Ok(None) => {
                self.records.insert(
                    name,
                    Record {
                        parts,
                        status: Status::Incomplete,
                    },
                );
                self.dirty = true;
                return Ok(false);
            }
            Ok(Some(t)) => *t,
            Err(_) => (0, 0),
        };
        // An earlier extraction or a slow index read can outlast a download.
        let mut current = Scan::read(&self.args.folder)?;
        if !current.available(&name, &parts)
            || current.sets.remove(&name).unwrap_or_default() != parts
        {
            return Ok(false);
        }
        let status = Status::Running { id, files, bytes };
        self.records.insert(name.clone(), Record { parts, status });
        self.flush()?;
        let result =
            totals.and_then(|_| extract(&self.args, &archive, output, &self.secret, watch));
        if resume.is_none() && result.as_ref().is_err_and(download_changed) {
            self.records.remove(&name);
            self.dirty = true;
            return Ok(false);
        }
        let result = if resume.is_some() {
            result.context("cannot resume watch job. Check the archive, output and matching progress files before retrying with hatchzip extract --keep-archive")
        } else {
            result
        };
        self.finish(&name, files, bytes, start.elapsed(), result)
    }

    fn finish(
        &mut self,
        name: &str,
        files: usize,
        bytes: u64,
        elapsed: Duration,
        result: Result<()>,
    ) -> Result<bool> {
        let record = self.records.get_mut(name).unwrap();
        record.status = match &result {
            Ok(()) => Status::Done,
            Err(e) => {
                eprintln!("{name}: {e:#}");
                Status::Failed(format!("{e:#}"))
            }
        };
        if self.log.metadata()?.len() >= LIMIT {
            // Keep the lock on the active log throughout rotation.
            let mut previous = tempfile::NamedTempFile::new_in(&self.args.folder)?;
            self.log.rewind()?;
            std::io::copy(&mut self.log, &mut previous)?;
            previous.as_file().sync_all()?;
            previous.persist(self.args.folder.join(format!("{LOG}.1")))?;
            self.log.set_len(0)?;
            self.log.rewind()?;
        }
        receipt(&mut self.log, name, &record.status, files, bytes, elapsed)
            .context("writing watch receipt")?;
        self.flush()?;
        Ok(result.is_err())
    }
}

// A contiguous prefix can still lack its final volume. Read the index before
// any writable open and remember totals while all entries are still listed.
fn inspect(
    archive: &Path,
    output: &Path,
    parts: &Stamp,
    secret: &Secret,
    watch: Arc<storage::Watch>,
) -> Result<Option<(usize, u64)>> {
    let paths = parts.keys().map(|p| archive.with_file_name(p)).collect();
    if !session::volumes_written(archive, &paths) {
        return Ok(None);
    }
    let opened = crate::open_guarded(
        archive,
        Some(output.to_owned()),
        None,
        crate::Access::Read,
        secret.clone(),
        false,
        session::Volumes {
            given: &[],
            keep: true,
        },
        Some(watch),
    );
    match opened {
        Ok((State::Fresh(job, _), _)) => {
            // The normal tar reader permits EOF at an entry boundary to
            // support resume. For a download, insist on the two end blocks.
            if job.format_name == "tar"
                && job.storage.original_len().saturating_sub(job.tail_start) < 1024
            {
                return Ok(None);
            }
            let files = job
                .units
                .iter()
                .flat_map(|u| &u.items)
                .filter(|i| i.kind == Kind::File)
                .count();
            Ok(Some((files, job.remaining_size())))
        }
        Ok(_) => Ok(None),
        Err(e) if download_changed(&e) => Err(e),
        Err(e) if e.is::<archive::MissingVolume>() => Ok(None),
        Err(e)
            if storage::names_a_volume(archive)
                && !storage::is_split_zip(archive)
                && !e.is::<archive::Unsupported>()
                && !e.is::<PasswordNeeded>()
                && !e.is::<WrongPassword>() =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn extract(
    args: &Watch,
    archive: &Path,
    output: PathBuf,
    secret: &Secret,
    watch: Arc<storage::Watch>,
) -> Result<()> {
    let opts = Options {
        keep: true,
        watch: Some(watch),
        yes: true,
        keep_free: args.space.keep_free,
        ..Default::default()
    };
    match crate::extract(archive, Some(output), secret.clone(), &opts)? {
        Ended::Extracted { damaged: false, .. } => Ok(()),
        Ended::Extracted { .. } => bail!("extracted with damaged entries"),
        Ended::Full { .. } => bail!("not enough free space"),
        Ended::Stopped { code, .. } => bail!("extraction stopped ({})", crate::events::kind(code)),
    }
}

fn receipt(
    log: &mut File,
    archive: &str,
    status: &Status,
    files: usize,
    bytes: u64,
    elapsed: Duration,
) -> Result<()> {
    let reason = match status {
        Status::Failed(reason) => Some(reason),
        _ => None,
    };
    let line = serde_json::json!({
        "archive": archive, "result": if reason.is_some() { "failed" } else { "done" },
        "reason": reason, "files": files, "bytes": bytes, "duration_ms": elapsed.as_millis()
    });
    writeln!(log, "{line}")?;
    log.sync_all()?;
    Ok(())
}

fn download_changed(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.is::<storage::DownloadChanged>()
            || c.downcast_ref::<std::io::Error>()
                .and_then(|io| io.get_ref())
                .is_some_and(|inner| inner.is::<storage::DownloadChanged>())
            || c.downcast_ref::<archive::Damaged>()
                .is_some_and(|d| download_changed(&d.0))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_changed_matches_io_and_damaged_wrappers() {
        let direct = anyhow::Error::from(storage::DownloadChanged);
        assert!(download_changed(&direct));

        let io_err = anyhow::Error::from(std::io::Error::other(storage::DownloadChanged));
        assert!(download_changed(&io_err));

        let wrapped = io_err.context("reading volume");
        assert!(download_changed(&wrapped));

        let damaged = anyhow::Error::from(archive::Damaged(wrapped));
        assert!(download_changed(&damaged));

        let other = anyhow::anyhow!("unrelated");
        assert!(!download_changed(&other));
    }

    #[test]
    fn scan_groups_mixed_case_and_rollover_split_sets() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for name in [
            "Game.Part1.rar",
            "Game.Part2.rar",
            "mixed.Z01",
            "mixed.zip",
            "Title.Z01",
            "Title.Zip",
        ] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        for i in 1..=10 {
            fs::write(dir.join(format!("roll.part{i}.rar")), b"x").unwrap();
        }

        let scan = Scan::read(dir).unwrap();
        assert_eq!(scan.sets.len(), 4);
        assert_eq!(
            scan.sets["Game.Part1.rar"]
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            ["Game.Part1.rar", "Game.Part2.rar"]
        );
        assert_eq!(scan.sets["roll.part1.rar"].len(), 10);
        assert!(scan.sets["roll.part1.rar"].contains_key("roll.part1.rar"));
        assert!(scan.sets["roll.part1.rar"].contains_key("roll.part10.rar"));
        assert_eq!(
            scan.sets["mixed.Z01"].keys().cloned().collect::<Vec<_>>(),
            ["mixed.Z01", "mixed.zip"]
        );
        assert_eq!(
            scan.sets["Title.Z01"].keys().cloned().collect::<Vec<_>>(),
            ["Title.Z01", "Title.Zip"]
        );
    }
}
