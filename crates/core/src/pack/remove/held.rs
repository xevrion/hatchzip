//! A pack whose caller lists the folder and opens its files. Only the caller
//! can unlink a document. A batch is offered to it only after commit.
use super::super::continuity;
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Deserialize)]
pub struct Document {
    pub name: String,
    pub size: u64,
    pub modified: i64,
    pub inode: u64,
    pub directory: bool,
    /// In the original listing and still in the folder at resume.
    pub present: bool,
    /// Only a fresh descriptor matching the original selection permits
    /// dropping a tail entry. Its name alone can belong to a new photo.
    #[serde(default)]
    pub confirmed: bool,
}

#[derive(Deserialize)]
pub struct Request {
    /// Random id saved with the original listing in private storage.
    pub id: String,
    pub source: PathBuf,
    pub archive: PathBuf,
    pub documents: Vec<Document>,
    pub remove: bool,
    pub compress: bool,
    pub resume: bool,
    /// A saved selection cannot prove the originals of an uncommitted
    /// batch are still present. Only a fresh listing can do that.
    #[serde(default)]
    pub unlisted: bool,
    #[serde(default)]
    pub hashes: HashMap<String, [u8; 32]>,
}

#[derive(Serialize)]
pub struct Space {
    pub free: u64,
    pub needed: u64,
}

#[derive(Default, Serialize)]
pub struct Report {
    pub packed: usize,
    pub both: u64,
    pub removed: usize,
    pub freed: u64,
    pub size: u64,
    pub kept: Vec<(String, String)>,
}

/// Another descriptor in the provider may share the file offset. Each pass
/// starts at zero and never moves that offset, even on a deflate retry.
struct Input<'a> {
    file: &'a File,
    offset: u64,
}

impl Read for Input<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = platform::read_at(self.file, buf, self.offset)?;
        self.offset += n as u64;
        Ok(n)
    }
}

impl Seek for Input<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.offset = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::Current(n) => self.offset.checked_add_signed(n),
            SeekFrom::End(n) => self.file.metadata()?.len().checked_add_signed(n),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.offset)
    }
}

/// Each entry covers exactly the interval up to the next local header.
/// A torn append therefore still authenticates every byte it commits.
pub(super) fn stored_hash(file: &File, start: u64, end: u64) -> Result<[u8; 32]> {
    range_hash(file, start, end, true)
}

pub(super) fn range_hash(mut file: &File, start: u64, end: u64, paired: bool) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    file.seek(SeekFrom::Start(start))?;
    let mut hash = Sha256::new();
    // The checkpoint itself changes at each commit. Hash the surrounding
    // header and payload, including the extra field's type and length.
    let mut start = start;
    if paired && start == 0 && end >= 30 {
        let at = continuity::position(file)?;
        let mut header = vec![0; at as usize];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut header)?;
        hash.update(&header);
        start = at + continuity::WIDTH as u64;
        file.seek(SeekFrom::Start(start))?;
    }
    let mut remaining = end.checked_sub(start).context("invalid pack offsets")?;
    let mut buf = vec![0; 128 * 1024];
    while remaining > 0 {
        let n = remaining.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..n])?;
        hash.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(hash.finalize().into())
}

pub(super) fn verify_prefix(file: &File, j: &Journal) -> Result<()> {
    j.verify(file)?;
    if let Some(inode) = j.work_inode
        && inode != platform::file_identity(file)?.file
    {
        bail!("The unfinished archive was replaced. Put the original file back before continuing");
    }
    let mut damaged = vec![];
    let mut start = 0;
    for (i, e) in j.entries.iter().enumerate() {
        let end = j
            .entries
            .get(i + 1)
            .map_or(j.committed_len, |next| next.offset);
        let valid = || -> Result<bool> {
            let data = read_header(file, e)?;
            if e.offset != start
                || data.checked_add(e.compressed) != Some(end)
                || (j.paired && e.stored_hash != Some(stored_hash(file, start, end)?))
            {
                return Ok(false);
            }
            if !e.encrypted {
                decode_and_compare(file, e, data, None, None)?;
            }
            Ok(true)
        };
        match valid() {
            Ok(true) => {}
            Ok(false) => damaged.push(e.name.clone()),
            Err(err) => damaged.push(format!("{} ({err})", e.name)),
        }
        start = end;
    }
    if !damaged.is_empty() {
        bail!(
            "Damaged packed files: {}. Keep the archive and its journal",
            damaged.join(", ")
        );
    }
    if start != j.committed_len {
        bail!("The pack journal does not cover the committed archive");
    }
    Ok(())
}

pub(super) fn verify_complete(p: &Places, j: &Journal) -> Result<()> {
    let path = if present(&p.work)? {
        &p.work
    } else {
        &p.archive
    };
    if j.paired {
        j.check_continuity(&p.journal)?;
    }
    let file = platform::open_read_no_follow(path)
        .with_context(|| format!("opening {}", platform::shown_path(path)))?;
    verify_file(&file, j)
}

pub(super) fn verify_file(file: &File, j: &Journal) -> Result<()> {
    verify_prefix(file, j)?;
    let len = file.metadata()?.len();
    if Some(len) != j.final_len
        || (j.paired && j.index_hash != Some(stored_hash(file, j.committed_len, len)?))
    {
        bail!("The ZIP index changed. Keep the archive and its journal");
    }
    verify_journal_index(file, j)
}

pub struct Pack {
    places: Places,
    journal: Journal,
    writer: Option<Writer>,
    lock: Option<platform::Exclusive>,
    remove: bool,
    reserve: u64,
    todo: Vec<Document>,
    next: usize,
    committed: HashMap<String, usize>,
    removable: Vec<(String, Identity)>,
    /// A checked batch is valid only while both files still match the ones flushed.
    durable: Option<(Identity, Identity)>,
    report: Report,
}

pub fn source_hash(file: &File, size: u64, prefix: u64) -> Result<[u8; 32]> {
    if file.metadata()?.len() != size || prefix > size {
        bail!("The source changed size. Nothing was cut");
    }
    content_hash(Input { file, offset: 0 }.take(prefix), Some((prefix, None)))
}

impl Request {
    pub fn tail(&self) -> Result<Vec<(String, u64, u64)>> {
        let (p, j, resuming) = self.prepare()?;
        let mut names = vec![];
        if resuming && !j.done {
            let f = platform::open_read_no_follow(&p.work)?;
            check_tail(&f, &p, &j, f.metadata()?.len(), Tail::List(&mut names))?;
        }
        Ok(names)
    }

    fn prepare(&self) -> Result<(Places, Journal, bool)> {
        let mut p = named(&self.archive)?;
        p.source.clone_from(&self.source);
        if p.archive
            .to_string_lossy()
            .to_lowercase()
            .starts_with(&format!("{}/", p.source.to_string_lossy().to_lowercase()))
            || self.id.is_empty()
        {
            bail!("Choose a destination outside the folder to pack");
        }
        let mut names = HashSet::new();
        let mut folders = vec![];
        for d in &self.documents {
            if !journal::inside(&d.name)
                || d.name
                    .split('/')
                    .any(|part| super::super::name_refusal(part).is_some())
                || d.name.len() >= u16::MAX as usize
                || !names.insert(d.name.to_lowercase())
                || d.size > i64::MAX as u64
            {
                bail!("Can't safely pack '{}'. Rename it and try again", d.name);
            }
            if d.directory {
                folders.push(Folder {
                    name: d.name.clone(),
                    mode: 0o40755,
                    mtime: Some(d.modified / 1000),
                });
            }
        }
        if present(&p.journal)? {
            let j = Journal::load(&p.journal)?;
            if !self.resume
                || j.id != self.id
                || j.work_inode.is_none()
                || j.archive != p.archive
                || (!j.restoring && j.source != self.source)
                || j.encrypted
                || j.items.is_some()
                || j.entries
                    .iter()
                    .any(|e| e.link || !names.contains(&e.name.to_lowercase()))
            {
                bail!("The pack journal does not match this run. Keep the unfinished archive");
            }
            if j.restoring && !j.done {
                bail!("Finish restoring this archive first");
            }
            return Ok((p, j, true));
        }
        if self.resume {
            bail!("The pack journal is missing. Put it back before continuing");
        }
        if present(&p.archive)? || present(&p.work)? {
            bail!(
                "{} is already in use. Keep the archive and check its journal",
                p.archive.display()
            );
        }
        let folder = FolderId::of(&p.source).unwrap_or(FolderId { file: 0, volume: 0 });
        let j = Journal::new(
            self.id.clone(),
            (&p.source, folder.saved(&p.source, p.folder())),
            &p.archive,
            if self.compress {
                Method::Deflate(6)
            } else {
                Method::Store
            },
            false,
            false,
            folders,
            None,
        );
        Ok((p, j, false))
    }

    fn reserve(&self) -> u64 {
        let (index, log) = room_for(
            self.documents
                .iter()
                .filter(|d| !d.directory)
                .map(|d| d.name.len() as u64),
            self.documents
                .iter()
                .filter(|d| d.directory)
                .map(|d| d.name.len() as u64),
            false,
        );
        index + 2 * log
    }

    pub fn plan(&self) -> Result<Space> {
        let (p, j, _) = self.prepare()?;
        let done: HashSet<_> = j.entries.iter().map(|e| &e.name).collect();
        let mut data = 0u64;
        for d in self
            .documents
            .iter()
            .filter(|d| !d.directory && d.present && !done.contains(&d.name))
        {
            let n = worst_document(d, j.method());
            data = if self.remove {
                data.max(n)
            } else {
                data.saturating_add(n)
            };
        }
        Ok(Space {
            free: fsutil::available_space(p.folder())?,
            needed: self.reserve().saturating_add(data),
        })
    }

    /// Finish and restore never request any source removals.
    pub fn start(self, finish_only: bool) -> Result<Pack> {
        let (p, mut j, resuming) = self.prepare()?;
        if finish_only && !resuming {
            bail!("Packing never started. The original files are still in the folder");
        }
        if !finish_only && !resuming {
            let space = self.plan()?;
            if space.needed > space.free {
                return Err(NoSpace(anyhow!(
                    "{} free, {} needed. Free some space and continue",
                    human(space.free),
                    human(space.needed)
                ))
                .into());
            }
        }
        let reserve = self.reserve();
        let mut report = Report {
            packed: j.entries.len(),
            ..Report::default()
        };
        let committed: HashMap<_, _> = j
            .entries
            .iter()
            .enumerate()
            .map(|(i, e)| (e.name.clone(), i))
            .collect();
        let mut todo = vec![];
        let mut listing = HashMap::new();
        for d in self.documents.into_iter().filter(|d| !d.directory) {
            if self.unlisted {
                if !finish_only {
                    bail!("Select the source folder again to continue packing");
                }
                continue;
            }
            if d.present {
                if d.confirmed {
                    listing.insert(d.name.clone(), d.size);
                }
                if !finish_only && !j.done && (self.remove || !committed.contains_key(&d.name)) {
                    todo.push(d);
                }
            } else if let Some(&at) = committed.get(&d.name) {
                if self.remove {
                    report.removed += 1;
                    report.freed += j.entries[at].size;
                }
            } else {
                report.kept.push((d.name, "missing".into()));
            }
        }
        if finish_only || j.done {
            report
                .kept
                .extend(j.kept.iter().map(|k| (k.name.clone(), k.why.clone())));
        }
        todo.sort_by_key(|d| !committed.contains_key(&d.name));
        let (lock, writer) = if j.done {
            // Publication and fresh restore validate the complete ZIP just
            // before naming it. An extraction in progress may be shorter.
            (None, None)
        } else {
            let file = if resuming {
                platform::open_existing_no_follow(&p.work)
            } else {
                platform::create_new_no_follow(&p.work)
            }
            .with_context(|| {
                format!(
                    "Open {} again. It holds these committed files: {}",
                    p.work.display(),
                    j.entries
                        .iter()
                        .map(|e| e.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
            let lock = platform::hold_exclusive(file).context("locking the unfinished archive")?;
            let len = lock.metadata()?.len();
            if len < j.committed_len {
                bail!(
                    "The unfinished archive is shorter than its journal. Put it back before continuing"
                );
            }
            if resuming {
                verify_prefix(&lock, &j)?;
                check_tail(&lock, &p, &j, len, Tail::Documents(&listing, &self.hashes))?;
                cut(&lock, &p.work, j.committed_len)?;
            } else {
                if len != 0 {
                    bail!("The unfinished archive is not empty. Keep it and choose a fresh name");
                }
                j.paired = true;
                j.work_inode = Some(platform::file_identity(&lock)?.file);
            }

            fsutil::sync_dir(p.folder())?;
            if !finish_only {
                j.kept.clear();
            }
            j.save_with(&p.journal, Some(&lock))?;
            let mut writer = Writer::resume(
                lock.try_clone()?,
                j.committed_len,
                j.entries.iter().map(record).collect(),
                j.zip64,
            )?;
            writer.checkpoint = j.checkpoint();
            (Some(lock), Some(writer))
        };
        Ok(Pack {
            places: p,
            journal: j,
            writer,
            lock,
            remove: self.remove,
            reserve,
            todo,
            next: 0,
            committed,
            removable: vec![],
            durable: None,
            report,
        })
    }
}

fn worst_document(d: &Document, method: Method) -> u64 {
    worst_entry(d.name.len() as u64, Some((d.size, true)), method, false)
}

impl Pack {
    pub fn report(&self) -> &Report {
        &self.report
    }

    pub fn needs(&self) -> Result<Vec<String>> {
        if !self.removable.is_empty() {
            bail!("Report the previous removals first");
        }
        let free = fsutil::available_space(self.places.folder())?;
        let mut sum = 0u64;
        let mut names = vec![];
        for d in self.todo[self.next..].iter().take(BATCH_MAX_FILES) {
            let old = self.committed.contains_key(&d.name);
            let n = if old {
                d.size
            } else {
                worst_document(d, self.journal.method())
            };
            if !names.is_empty()
                && (sum.saturating_add(n) > BATCH_MAX_BYTES
                    || old != self.committed.contains_key(&self.todo[self.next].name))
            {
                break;
            }
            if !old && sum.saturating_add(n).saturating_add(self.reserve) > free {
                if names.is_empty() {
                    return Err(NoSpace(anyhow!(
                        "{} free, {} needed. Free some space and continue",
                        human(free),
                        human(n.saturating_add(self.reserve))
                    ))
                    .into());
                }
                break;
            }
            sum += n;
            names.push(d.name.clone());
        }
        Ok(names)
    }

    pub fn feed(&mut self, files: Vec<(String, File)>, stop: &AtomicBool) -> Result<()> {
        let names = self.needs()?;
        if files.is_empty()
            || files
                .iter()
                .map(|(name, _)| name)
                .ne(names.iter().take(files.len()))
        {
            bail!("The requested batch changed. Continue to try again");
        }
        let count = files.len();
        let j = &mut self.journal;
        let writer = self
            .writer
            .as_mut()
            .context("the archive has already finished")?;
        writer.checkpoint = j.checkpoint();
        writer.reposition()?;
        let mut pending = vec![];
        for (i, (name, file)) in files.into_iter().enumerate() {
            if stop.load(Ordering::Relaxed) {
                return Err(Stopped.into());
            }
            let d = &self.todo[self.next + i];
            let id = platform::settled_identity(&file, platform::file_identity(&file)?);
            let millis = id
                .mtime
                .0
                .saturating_mul(1000)
                .saturating_add(i64::from(id.mtime.1 / 1_000_000));
            if !file.metadata()?.is_file()
                || id.file != d.inode
                || id.size != d.size
                || millis != d.modified
            {
                self.report.kept.push((name, "changed".into()));
                continue;
            }
            let entry = if let Some(&at) = self.committed.get(&name) {
                let e = &j.entries[at];
                if e.source.file != id.file || e.source.mtime != id.mtime || e.size != id.size {
                    self.report.kept.push((name, "changed".into()));
                    continue;
                }
                e.clone()
            } else {
                let mut input = Input {
                    file: &file,
                    offset: 0,
                };
                let mark = writer.mark();
                let meta = Meta {
                    name: &name,
                    mode: 0o100644,
                    mtime: file.metadata()?.modified().ok(),
                };
                if let Err(err) =
                    writer.add_file(&meta, &mut input, id.size, j.method(), stop, &mut |_| {})
                {
                    if err
                        .get_ref()
                        .is_some_and(|e| e.is::<Changed>() || e.is::<SourceRead>())
                    {
                        writer.rewind(mark)?;
                        self.report.kept.push((name, "changed".into()));
                        continue;
                    }
                    return Err(err.into());
                }
                if platform::file_identity(&file)? != id {
                    writer.rewind(mark)?;
                    self.report.kept.push((name, "changed".into()));
                    continue;
                }
                let r = writer.last().unwrap();
                journal::Entry {
                    name: name.clone(),
                    link: false,
                    offset: r.offset,
                    method: r.method,
                    compressed: r.compressed,
                    size: r.size,
                    crc: r.crc,
                    mode: meta.mode,
                    mtime: journal::secs(meta.mtime),
                    zip64: r.zip64_sizes,
                    encrypted: false,
                    stored_hash: None,
                    source: id,
                }
            };
            pending.push((entry, file, id));
        }
        crash_point("pack-after-compress");
        let archive = writer.settle()?;
        archive.sync_all().context("flushing the archive")?;
        let written = platform::file_identity(archive)?;
        crash_point("pack-after-flush");
        let before = (j.entries.len(), j.kept.len());
        let mut verified = vec![];
        for (mut entry, file, id) in pending {
            let mut input = Input {
                file: &file,
                offset: 0,
            };
            let data = read_header(archive, &entry)?;
            let diff = decode_and_compare(archive, &entry, data, Some(&mut input), None)?;
            if diff.is_some() || platform::file_identity(&file)? != id {
                self.report
                    .kept
                    .push((entry.name.clone(), "changed".into()));
                j.kept.push(Kept {
                    name: entry.name.clone(),
                    why: "changed".into(),
                    same: false,
                });
            } else if self.remove {
                verified.push((entry.name.clone(), id));
            }
            if !self.committed.contains_key(&entry.name) {
                entry.stored_hash = Some(stored_hash(
                    archive,
                    entry.offset,
                    data.checked_add(entry.compressed)
                        .context("invalid entry size")?,
                )?);
                j.entries.push(entry);
            }
        }
        if platform::file_identity(archive)? != written {
            bail!("The archive changed during verification. Keep it and continue");
        }
        crash_point("pack-after-verify");
        j.committed_len = writer.mark().0;
        j.append_with(&self.places.journal, before, self.lock.as_deref())?;
        crash_point("pack-after-journal");
        self.durable = Some((
            platform::file_identity(writer.file())?,
            j.check_continuity(&self.places.journal)?,
        ));
        self.removable = verified;
        self.next += count;
        self.report.packed = j.entries.len();
        Ok(())
    }

    pub fn removable(&self) -> Vec<&str> {
        self.removable.iter().map(|(n, _)| n.as_str()).collect()
    }

    /// Called with a newly opened descriptor immediately before provider deletion.
    pub fn matches(&self, name: &str, file: &File) -> Result<bool> {
        let Some((_, id)) = self.removable.iter().find(|(n, _)| n == name) else {
            return Ok(false);
        };
        let archive = platform::file_identity(self.lock.as_ref().context("pack ended")?)?;
        if self.durable != Some((archive, platform::path_identity(&self.places.journal)?))
            || platform::path_identity(&self.places.work)? != archive
            || archive.size < self.journal.committed_len
        {
            bail!("The unfinished archive moved or changed. Put it back before continuing");
        }
        Ok(platform::file_identity(file)? == *id)
    }

    pub fn removed(&mut self, results: Vec<Option<String>>) -> Result<()> {
        if results.len() != self.removable.len() {
            bail!("Incomplete removal report");
        }
        let j = &mut self.journal;
        let before = (j.entries.len(), j.kept.len());
        for ((name, id), reason) in self.removable.drain(..).zip(results) {
            let result = match reason {
                Some(why) => Removal::Kept(why, false),
                None => Removal::Removed,
            };
            if let Removal::Kept(why, same) = result {
                self.report.kept.push((name.clone(), why.clone()));
                j.kept.push(Kept { name, why, same });
            } else {
                self.report.removed += 1;
                self.report.freed += id.size;
            }
        }
        if j.kept.len() != before.1 {
            j.append_with(&self.places.journal, before, self.lock.as_deref())?;
        }
        Ok(())
    }

    pub fn finish(mut self, restore: Option<&Path>, stop: &AtomicBool) -> Result<Report> {
        if self.next != self.todo.len() || !self.removable.is_empty() {
            bail!("The current batch is unfinished");
        }
        let p = &self.places;
        self.journal.check_continuity(&p.journal)?;
        if let Some(writer) = self.writer.take() {
            if platform::path_identity(&p.work)? != platform::file_identity(writer.file())? {
                bail!("The unfinished archive moved. Put it back before continuing");
            }
            verify_prefix(writer.file(), &self.journal)?;
            let mut run = Run {
                places: p,
                method: self.journal.method(),
                journal: self.journal,
                writer,
                password: None,
                keep_free: 0,
                reserve: self.reserve,
                stop,
                left: vec![],
                unsure: false,
            };
            run.finish_archive("pack")?;
            self.journal = run.journal;
        } else if restore.is_none() && !self.journal.restoring {
            verify_complete(p, &self.journal)?;
        }
        drop(self.lock);
        let j = self.journal;
        self.report.size = j.final_len.context("the archive has no index")?;
        if let Some(into) = restore {
            match super::restore(&p.archive, Some(into), None, 0, stop, &mut || {
                crate::engine::Progress {
                    on_bytes: Box::new(|_| {}),
                    on_commit: Box::new(|_| {}),
                }
            })? {
                RestoreOutcome::Paused => return Err(Stopped.into()),
                RestoreOutcome::Finished(restored) => self.report.both = restored.both,
            }
        } else {
            if j.restoring {
                return Err(being_restored(&p.archive));
            }
            name_archive(p, self.report.size)?;
            forget(p)?;
        }
        Ok(self.report)
    }
}
