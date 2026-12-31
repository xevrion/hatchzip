//! A solid RAR 5 archive extracted in place: decoded front to back, and
//! freed behind the decoder at file boundaries and eligible RAR 5 blocks.
//!
//! Every file is compressed together with the files before it, so going on
//! after a crash takes the decoder's state, which the patched UnRAR saves
//! and restores (`snapshot`). The engine drives it as it drives a compressed
//! tar (`Run::stream_solid`). `docs/design/solid-rar.md` has the design:
//!
//! - The whole set is decoded once, writing nothing, before a byte of it is
//!   freed. That pass keeps the SHA-256 of the first [`NEXT`] bytes of every
//!   compressed file.
//! - At a file boundary the decoder's state is written to a
//!   snapshot file, read back into a second decoder, saved from there to the
//!   same bytes again, and that decoder has to give the next compressed
//!   file's first bytes before the journal names the point.
//! - Inside a file the verification walk restarts each segment on a fresh
//!   decoder. The writing walk compares output, cursor and snapshot hashes.
//!   The packed offset excludes read-ahead. Keep the header for reopening.
//! - A resumed run skips the consumed payload, compares the volumes with
//!   what the journal recorded of them ([`Volumes`]), and decodes everything
//!   from the restored state once, before anything is touched.

use std::ops::Range;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};

use super::{Damaged, File, Parsed, VolumeId};
use crate::archive::rar_volumes::{Volume, Volumes};
use crate::archive::storage::{Part, Storage};
use crate::archive::targz::{CodecKind, Inside, Profile};
use crate::archive::{Item, Kind, PasswordNeeded, Unit, WrongChecksum};
use crate::journal::Resume;
use crate::platform;

#[cfg(rar_snapshot)]
pub(super) use real::Solid;
#[cfg(not(rar_snapshot))]
pub(super) use stub::Solid;

/// UnRAR's smallest window, whatever dictionary a file names.
const MIN_WINDOW: u64 = 256 << 10;

/// How much of a compressed file's output a decoder restored from a
/// snapshot has to give before the snapshot is trusted.
const NEXT: u64 = 1 << 20;

/// What a snapshot holds besides the window, with room to spare.
const STATE_MARGIN: u64 = 4096;

/// Where a resumed run goes on: at the header of the first file not
/// extracted yet. Everything before it but each volume's first headers is
/// freed, whatever it reads as.
#[derive(Clone, Debug)]
pub(super) struct Start {
    pub volume: usize,
    /// Header offset in this volume. For an interrupted file, `at` is
    /// the next packed byte while `offset` still points to its header.
    pub offset: u64,
    pub at: u64,
    /// Header offset, durable output length and running CRC-32.
    piece: Option<(u64, u64, u32)>,
    /// The unit the point is in, by the offset it began at.
    pub unit: u64,
}

impl Start {
    pub fn of(point: &Resume, parts: &[Part]) -> Result<Self> {
        let stream = point.stream.as_deref().filter(|s| {
            s.kind == CodecKind::Rar && s.rar.as_ref().is_some_and(|v| v.0.len() == parts.len())
        });
        if stream.is_none() || !point.bit.is_multiple_of(8) {
            bail!(
                "the journal's resume point does not belong to a solid RAR. The archive will not \
                 be modified"
            );
        }
        if !cfg!(rar_snapshot) {
            return Err(super::unsupported(
                "the journal's resume point is inside a solid RAR, which this build cannot \
                 resume from; complete the extraction with the build that started it",
            ));
        }
        let at = point.bit / 8;
        let piece = if point.written > 0 {
            let s = stream.unwrap();
            if parts.len() != 1 || s.tar_pos < point.unit || s.tar_pos >= at || s.inside.is_none() {
                bail!("invalid solid RAR block checkpoint");
            }
            Some((s.tar_pos, point.written, point.crc))
        } else {
            None
        };
        let found = parts
            .iter()
            .enumerate()
            .find(|(_, p)| (p.start..p.start.saturating_add(p.len)).contains(&at));
        let Some((volume, part)) = found.filter(|_| at > point.unit) else {
            bail!("the journal's resume point is outside the archive, which will not be modified");
        };
        Ok(Self {
            volume,
            piece,
            offset: piece.map_or(at, |p| p.0) - part.start,
            at,
            unit: point.unit,
        })
    }
}

impl File {
    /// Whether UnRAR's decoder runs for this file. It does for an empty one
    /// too, whose data can hold the tables the next file uses.
    fn decodes(&self) -> bool {
        !self.dir && self.redirect.is_none() && !self.stored
    }

    fn window(&self) -> u64 {
        self.dict.max(MIN_WINDOW)
    }
}

/// The largest window of the files the decoder runs for.
fn window(files: &[File]) -> u64 {
    let windows = files.iter().filter(|f| f.decodes()).map(File::window);
    windows.max().unwrap_or(MIN_WINDOW)
}

/// The memory this process may use. The test suite lowers it.
fn memory() -> Option<u64> {
    match crate::engine::test_knob("HATCHZIP_MEMORY_KIB") {
        Some(kib) => Some(u64::from(kib) << 10),
        None => platform::memory(),
    }
}

/// Whether two windows of this size may be held at once, as a resume point
/// does for a moment: they take at most half of the memory, or 32 MiB each
/// where nobody says how much there is.
fn two_fit(window: u64) -> bool {
    match memory() {
        Some(all) => window.saturating_mul(4) <= all,
        None => window <= 32 << 20,
    }
}

/// Why this solid archive can't be freed as it is extracted, if it can't.
fn refusal(storage: &Storage, files: &[File], parsed: &Parsed) -> Option<String> {
    let solid = |why: &str| {
        Some(format!(
            "this RAR archive is solid: each file is compressed together with the files before \
             it, so it can only be decoded from the start in one pass. {why}, so it cannot be \
             extracted in place"
        ))
    };
    if !cfg!(rar_snapshot) {
        return solid(
            "Its space could not be released until the whole archive is extracted, and an \
             interrupted extraction could not resume",
        );
    }
    if parsed.rar4 {
        return solid(
            "HatchZip cannot save where a RAR 4 decoder stopped, and an interrupted extraction \
             could not resume",
        );
    }
    if storage.is_held() {
        return solid("HatchZip cannot free it yet when an app hands it over open");
    }
    if storage.selected_volumes() {
        return solid("HatchZip cannot free it yet when its volumes are in several folders");
    }
    if let Some(f) = files.iter().find(|f| f.decodes() && f.rar7) {
        return solid(&format!(
            "'{}' uses the RAR 7 algorithm, and HatchZip cannot save where its decoder stopped",
            crate::one_line(&f.name)
        ));
    }
    if let Some(f) = files.iter().find(|f| !f.dir && !f.link && !f.summed) {
        return solid(&format!(
            "'{}' has no checksum, so damage in it could not be noticed before the archive is \
             freed",
            crate::one_line(&f.name)
        ));
    }
    if let Some(f) = files.iter().find(|f| f.encrypted && f.check.is_none()) {
        return solid(&format!(
            "'{}' is encrypted without a check value for the password",
            crate::one_line(&f.name)
        ));
    }
    // A decoder that went on may still have the larger window of an earlier
    // group and accept what a restored one refuses. RAR writes none.
    let mut group = None;
    for f in files.iter().filter(|f| f.decodes()) {
        match group.filter(|_| f.solid) {
            Some(first) if f.window() > first => {
                return solid("Its dictionary grows from one file to the next");
            }
            Some(_) => {}
            None => group = Some(f.window()),
        }
    }
    let window = window(files);
    let size = crate::human(window);
    if window > platform::RAR_DICT_MAX {
        return solid(&format!(
            "Its dictionary is {size}, and up to {} can be saved to resume an interrupted \
             extraction",
            crate::human(platform::RAR_DICT_MAX)
        ));
    }
    if !two_fit(window) {
        return solid(&format!(
            "Its dictionary is {size}, and freeing the archive as it is extracted takes two of \
             that in memory, which may be half of what this computer has"
        ));
    }
    None
}

/// The first file from `files[i]` on whose decoding needs the decoder as it
/// is in front of `files[i]`. Files the decoder does not run for don't
/// count, whatever their solid flag says: only one that is decompressed with
/// the flag off starts the decoder over.
fn needs_state(files: &[File], i: usize) -> Option<usize> {
    let next = i + files[i..].iter().position(File::decodes)?;
    files[next].solid.then_some(next)
}

/// Only members that inherit a dictionary and have a whole packed extent.
fn can_split(f: &File) -> bool {
    f.solid
        && f.decodes()
        && f.rar5
        && !f.rar7
        && !f.encrypted
        && f.crc_each
        && f.crc.is_some()
        && f.known
        && f.dict <= 64 << 20
        && f.pieces.len() == 1
}

/// The space plan, worked out from the headers. `from` is the archive byte
/// decoding begins at, and `points` whether the decoder can be saved.
fn profile(files: &[File], items: &[Item], from: u64, points: bool) -> Profile {
    let mut p = Profile::default();
    let (mut out, mut last) = (0u64, 0u64);
    let mut solid = 0u64;
    let mut saves = false;
    for (i, (f, item)) in files.iter().zip(items).enumerate() {
        let state = needs_state(files, i).is_some();
        if i > 0 && (points || !state) {
            let consumed = f.start.saturating_sub(from);
            p.lead = p.lead.max(i128::from(out) - i128::from(consumed));
            p.gap = p.gap.max(out - last);
            last = out;
            saves |= state;
        }
        let padded = item.size.checked_next_multiple_of(4096).unwrap_or(u64::MAX);
        match item.kind {
            Kind::File => out = out.saturating_add(padded),
            _ => p.links = p.links.saturating_add(padded),
        }
        if f.decodes() {
            solid = solid.saturating_add(item.size);
        }
    }
    p.gap = p.gap.max(out - last);
    p.files = out;
    if saves {
        // Two verified copies and one atomic replacement in flight.
        p.side = 3 * (window(files).min(solid.saturating_add(MIN_WINDOW)) + STATE_MARGIN);
    }
    p
}

/// What was read of one header: where it is in its volume, and the SHA-256
/// of its bytes as they are stored.
type Seen = (usize, u64, [u8; 32]);

/// What the journal records of every volume as the archive was opened, the
/// headers it is worked out from, and where a resumed run starts.
struct Record {
    start: Option<Start>,
    volumes: Volumes,
    headers: Vec<Seen>,
}

impl Record {
    /// Reads the headers again, as they are stored: a hash of decrypted ones
    /// would let the journal confirm a guess at encrypted names.
    fn read(
        storage: &Storage,
        parsed: &Parsed,
        ids: &[Option<VolumeId>],
        before: Option<&Volumes>,
    ) -> Result<Self> {
        use std::io::{Read, Seek, SeekFrom};

        let mut reader = storage.reader(None);
        let mut bytes = |range: Range<u64>| -> Result<Vec<u8>> {
            let mut b = vec![0; usize::try_from(range.end - range.start)?];
            reader.seek(SeekFrom::Start(range.start))?;
            reader.read_exact(&mut b)?;
            Ok(b)
        };
        let parts = storage.parts();
        let mut headers = Vec::with_capacity(parsed.places.len());
        for (v, place) in &parsed.places {
            let sum = Sha256::digest(bytes(place.clone())?).into();
            headers.push((*v, place.start - parts[*v].start, sum));
        }
        let mut volumes = Vec::with_capacity(parts.len());
        for (v, part) in parts.iter().enumerate() {
            let (id, device) = match ids.get(v) {
                Some(Some(VolumeId::Number { file, volume })) => (Some(*file), Some(*volume)),
                _ => (None, None),
            };
            let volume = match (parsed.heads.get(&v), before.and_then(|b| b.0.get(v))) {
                (Some(&kept), _) => Volume {
                    id,
                    device,
                    remaining_sha256: Vec::new(),
                    kept,
                    kept_sha256: Sha256::digest(bytes(part.start..part.start + kept)?).to_vec(),
                    headers_sha256: Vec::new(),
                    from: 0,
                    ends: Vec::new(),
                    sums: Vec::new(),
                    left: false,
                },
                // Before the point: nothing was read of it, and what the
                // journal has is what it is held to.
                (None, Some(was)) => was.clone(),
                (None, None) => bail!("volume {} has no main header", v + 1),
            };
            volumes.push(volume);
        }
        Ok(Self {
            start: parsed.start.clone(),
            volumes: Volumes(volumes),
            headers,
        })
    }

    /// The SHA-256 over the headers of volume `v` behind its first ones and
    /// from `from` on, with where each is.
    fn sum(&self, v: usize, from: u64) -> Vec<u8> {
        let from = from.max(self.volumes.0[v].kept);
        let mut all = Sha256::new();
        for (_, at, sum) in self.headers.iter().filter(|h| h.0 == v && h.1 >= from) {
            all.update(at.to_le_bytes());
            all.update(sum);
        }
        all.finalize().to_vec()
    }

    /// What the journal records of the volumes at a point at `offset` of
    /// volume `volume`.
    fn at(&self, volume: usize, offset: u64) -> Volumes {
        let mut volumes = self.volumes.clone();
        for (v, entry) in volumes.0.iter_mut().enumerate() {
            entry.headers_sha256 = match v.cmp(&volume) {
                std::cmp::Ordering::Less => Vec::new(),
                std::cmp::Ordering::Equal => self.sum(v, offset),
                std::cmp::Ordering::Greater => self.sum(v, 0),
            };
        }
        volumes
    }

    /// Compares the volumes with what the journal recorded at the point.
    /// A missing or shortened earlier volume is no longer needed. A
    /// same-length one still has to account for every consumed byte.
    fn check(&mut self, storage: &Storage, start: &Start, was: &Volumes) -> Result<()> {
        let now = self.at(start.volume, start.offset);
        for (v, part) in storage.parts().iter().enumerate() {
            let (now, was) = (&now.0[v], &was.0[v]);
            if part.start < start.at {
                let file = storage.volume_for_reading(v);
                if v < start.volume
                    && (was.left
                        || file
                            .as_ref()
                            .ok()
                            .and_then(|f| f.metadata().ok())
                            .is_none_or(|m| m.len() != part.len))
                {
                    self.volumes.0[v].left = true;
                    continue;
                }
                let file = file.with_context(|| format!("opening {}", part.path.display()))?;
                let end = (start.at - part.start).min(part.len);
                if !was
                    .consumed_matches(&file, end)
                    .with_context(|| format!("checking {}", part.path.display()))?
                {
                    return Err(Damaged(anyhow!(
                        "{} does not match the consumed bytes recorded at the RAR resume point. \
                         Nothing was modified. Put the original volume back and run the same command again",
                        part.path.display()
                    )).into());
                }
                if v < start.volume {
                    self.volumes.0[v].left = !was.same_file(&file, part.len).unwrap_or(false);
                    continue;
                }
            }
            let same = now.kept == was.kept
                && now.kept_sha256 == was.kept_sha256
                && now.headers_sha256 == was.headers_sha256;
            if !same {
                return Err(Damaged(anyhow!(
                    "{} is not the volume this extraction began with: its headers are not \
                         the ones it read. Nothing was modified. Put the right volume in its \
                         place and run the same command again",
                    part.path.display()
                ))
                .into());
            }
        }
        Ok(())
    }
}

/// Makes a solid archive one the engine frees as it extracts it, or says
/// why it can't be. With `point`, a resumed run's, there is no such answer:
/// what stops the run then is an error, found before anything is touched.
pub(super) fn open(
    storage: &Arc<Storage>,
    files: &Arc<Vec<File>>,
    unit: &Unit,
    parsed: &Parsed,
    ids: &[Option<VolumeId>],
    password: Option<&str>,
    point: Option<&Resume>,
) -> Result<std::result::Result<Solid, String>> {
    let Some(start) = &parsed.start else {
        if let Some(why) = refusal(storage, files, parsed) {
            return Ok(Err(why));
        }
        let record = Record::read(storage, parsed, ids, None)?;
        return Solid::new(storage, files, unit, record, password, true, None).map(Ok);
    };
    let stream = point.and_then(|p| p.stream.as_deref());
    let was = stream
        .and_then(|s| s.rar.as_ref())
        .ok_or_else(|| anyhow!("the journal's resume point names no volumes"))?;
    let mut record = Record::read(storage, parsed, ids, Some(was))?;
    record.check(storage, start, was)?;
    // Decoding everything once more needs the password now, not later.
    if files.iter().any(|f| f.encrypted) && password.is_none() {
        return Err(PasswordNeeded.into());
    }
    let state = stream.and_then(|s| s.inside.clone());
    if needs_state(files, 0).is_some() != state.is_some() {
        bail!("the journal's resume point does not match the archive, which will not be modified");
    }
    if let Some((header, done, _)) = start.piece {
        let f = files.first().context("missing interrupted RAR file")?;
        let Some(crate::archive::targz::TarAt::File {
            path,
            size,
            data_start,
            ..
        }) = stream.map(|s| &s.at)
        else {
            bail!("missing solid RAR file cursor")
        };
        if !can_split(f)
            || f.start != header
            || f.size != *size
            || done >= f.size
            || *path != unit.items[0].path
            || *data_start != f.pieces[0].0
            || start.at <= *data_start
            || start.at - *data_start >= f.pieces[0].1
        {
            bail!("invalid solid RAR file cursor");
        }
    }
    let largest = window(files).max(state.as_ref().map_or(0, |s| u64::from(s.dict)));
    if largest > platform::RAR_DICT_MAX {
        return Err(super::unsupported(format!(
            "this extraction needs a dictionary of {}, and this build resumes with up to {}. \
             Nothing was modified; complete it on the computer that started it",
            crate::human(largest),
            crate::human(platform::RAR_DICT_MAX)
        )));
    }
    let solid = Solid::new(
        storage,
        files,
        unit,
        record,
        password,
        two_fit(largest),
        state,
    )?;
    solid
        .check()
        .map_err(|e| match e.chain().any(|c| c.is::<WrongChecksum>()) {
            true => Damaged(e).into(),
            false => e,
        })
        .with_context(|| {
            let name = storage.primary().file_name().unwrap_or_default();
            format!("checking {} (nothing was changed)", name.to_string_lossy())
        })?;
    Ok(Ok(solid))
}

#[cfg(rar_snapshot)]
mod real {
    use std::collections::HashMap;
    use std::fs;
    use std::io::{self, Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
    use std::sync::{Mutex, PoisonError};
    use std::thread::{self, JoinHandle};

    use super::super::{
        BadData, Msg, Session, Symlink, failure, flip_after_open, native, volumes_read,
    };
    use super::*;
    use crate::archive::targz::{Event, StreamPoint, TarAt};
    use crate::archive::{Keep, OverBudget, ReadChanged, SolidStream, SolidWalker, WrongPassword};

    pub struct Solid {
        core: Arc<Core>,
        profile: Profile,
        /// See [`SolidStream::heads`].
        heads: Vec<u64>,
    }

    /// What the walks of one opened archive share.
    struct Core {
        storage: Arc<Storage>,
        files: Arc<Vec<File>>,
        items: Vec<Item>,
        password: Option<String>,
        /// Where the unit begins, which a point is recorded under.
        unit: u64,
        /// The decoder in front of the first file of a resumed run.
        state: Option<Inside>,
        record: Record,
        /// Whether a decoder's state may be saved here.
        points: bool,
        /// How each compressed file's output begins, by its index, from the
        /// first walk that decoded it.
        firsts: Mutex<HashMap<usize, First>>,
        /// The verification walk records each segment by file and output offset.
        /// The writing walk must reproduce both the bytes and the decoder state.
        cuts: Mutex<HashMap<(usize, u64), Cut>>,
        split: bool,
        /// A walk went to the end, so every checksum passed.
        checked: AtomicBool,
    }

    /// The length and SHA-256 of the first [`NEXT`] bytes of a file, or of
    /// all of a smaller one.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct First {
        len: u64,
        sha256: Vec<u8>,
    }

    #[derive(Clone, PartialEq, Eq)]
    struct Cut {
        end: [u64; 3],
        hash: Vec<u8>,
        state: Vec<u8>,
    }

    impl Solid {
        pub(super) fn new(
            storage: &Arc<Storage>,
            files: &Arc<Vec<File>>,
            unit: &Unit,
            record: Record,
            password: Option<&str>,
            points: bool,
            state: Option<Inside>,
        ) -> Result<Self> {
            let from = record.start.as_ref().map_or(unit.start, |s| s.at);
            let split = points
                && storage.parts().len() == 1
                && password.is_none()
                && window(files) <= 64 << 20
                && !files.iter().any(|f| f.encrypted);
            if record.start.as_ref().is_some_and(|s| s.piece.is_some()) && !split {
                bail!("cannot restore this solid RAR block");
            }
            let core = Core {
                split,
                cuts: Mutex::default(),
                storage: storage.clone(),
                files: files.clone(),
                items: unit.items.clone(),
                password: password.map(str::to_string),
                unit: unit.start,
                state,
                points,
                firsts: Mutex::default(),
                checked: AtomicBool::new(false),
                record,
            };
            let mut plan = profile(files, &core.items, from, points);
            if core.split && files.iter().enumerate().any(|(i, _)| core.pieces(i)) {
                let mut items = core.items.clone();
                let mut gap = 0;
                let step = core.step();
                let mut lead = 0i128;
                for (i, item) in items.iter_mut().enumerate() {
                    if core.pieces(i) {
                        item.size -= core.cursor(i)[1];
                        gap = gap.max(step + (4 << 20));
                        lead += i128::from(
                            item.size
                                .saturating_sub(files[i].pieces[0].1 - core.cursor(i)[0]),
                        );
                    } else {
                        gap = gap.max(item.size);
                    }
                }
                plan = profile(files, &items, from, points);
                plan.gap = gap;
                plan.lead = plan.lead.max(lead);
                plan.side = 3 * (window(files) + STATE_MARGIN);
                plan.estimated = true;
            }
            Ok(Self {
                profile: plan,
                heads: core.record.volumes.0.iter().map(|v| v.kept).collect(),
                core: Arc::new(core),
            })
        }

        pub fn start(&self) -> Option<Start> {
            self.core.record.start.clone()
        }

        /// UnRAR in front of the first file, with the decoder it needs.
        pub fn session(&self) -> Result<Session> {
            self.core.session()
        }

        /// Decodes everything once, writing nothing, within the budget the
        /// front end set for opening an archive, if any.
        pub fn check(&self) -> Result<()> {
            let core = &self.core;
            let from = core.record.start.as_ref().map_or(0, |s| s.at);
            core.storage
                .expect_reads(core.storage.original_len() - from);
            let reads = core.storage.reads();
            let budget = reads.budget();
            let mut walk = Walk::new(core.clone())?;
            let mut decoded = 0u64;
            loop {
                match walk.next(usize::MAX)? {
                    Event::End => return Ok(()),
                    Event::Data(d) => decoded = decoded.saturating_add(d.len() as u64),
                    // UnRAR reads the volumes itself, so what it read is
                    // counted file by file.
                    Event::FileEnd => {
                        let pieces = &core.files[walk.next - 1].pieces;
                        let read = pieces.iter().map(|p| p.1).sum();
                        reads.done.fetch_add(read, Ordering::Relaxed);
                    }
                    _ => {}
                }
                if budget.is_some_and(|b| b.exceeded(walk.next, decoded)) {
                    return Err(OverBudget.into());
                }
            }
        }
    }

    impl SolidStream for Solid {
        fn profile(&self) -> &Profile {
            &self.profile
        }

        fn walk(&self, from: Option<&Resume>) -> Result<Box<dyn SolidWalker>> {
            // The archive was opened at the point, and at no other.
            let at = from.map(|r| r.bit / 8);
            if at != self.core.record.start.as_ref().map(|s| s.at) {
                bail!("the archive was opened at another resume point than the journal's");
            }
            Ok(Box::new(Walk::new(self.core.clone())?))
        }

        fn verified(&self) -> bool {
            self.core.checked.load(Ordering::Relaxed)
        }

        fn step(&self) -> u64 {
            window(&self.core.files)
        }

        fn heads(&self) -> &[u64] {
            &self.heads
        }

        fn rar_volumes(&self) -> Option<&Volumes> {
            Some(&self.core.record.volumes)
        }

        fn point_bound(&self) -> u64 {
            let volumes = self.heads.len() as u64;
            let pieces = self.core.storage.original_len() / (16 << 20)
                + volumes
                + 2 * (self.profile.files / (1 << 20));
            volumes * 512 + pieces * 96
        }
    }

    impl Core {
        fn step(&self) -> u64 {
            (crate::engine::stream_threshold() / 2)
                .max(window(&self.files))
                .max(NEXT)
        }
        /// Packed offset relative to the file data, output length and CRC-32.
        fn cursor(&self, i: usize) -> [u64; 3] {
            if i == 0
                && let Some(s) = &self.record.start
                && let Some((_, done, crc)) = s.piece
            {
                return [s.at - self.files[i].pieces[0].0, done, u64::from(crc)];
            }
            [0; 3]
        }
        fn pieces(&self, i: usize) -> bool {
            self.split
                && can_split(&self.files[i])
                && (self.cursor(i)[1] > 0
                    || self.files[i].size >= crate::engine::stream_threshold().max(8 << 20))
        }

        fn firsts(&self) -> std::sync::MutexGuard<'_, HashMap<usize, First>> {
            self.firsts.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn open(&self, volume: usize) -> Result<Session> {
            let mode = native::RAR_OM_EXTRACT;
            let password = self.password.as_deref();
            Session::open(&self.storage, volume, mode, password, 0, None)
        }

        fn session(&self) -> Result<Session> {
            let Some(start) = &self.record.start else {
                return self.open(0);
            };
            let mut session = self.open(start.volume)?;
            session.begin(start)?;
            if let Some(state) = &self.state {
                self.restore(&mut session, state)?;
            }
            Ok(session)
        }

        /// Loads the decoder the journal's point names. Without it nothing
        /// behind the point can be decoded, and what is before the point is
        /// gone, so this stops the run before anything is touched.
        fn restore(&self, session: &mut Session, state: &Inside) -> Result<()> {
            let path = state
                .state_file
                .as_ref()
                .ok_or_else(|| anyhow!("the journal's resume point names no snapshot file"))?;
            let lost = |why: &str| {
                anyhow!(
                    "{} {why}. It holds what the extraction needs to go on from where it stopped, \
                     and the archive before that point is already freed: put the file back to go \
                     on, as without it this extraction cannot be completed. The files extracted \
                     before that point are in the output folder; nothing was modified",
                    path.display()
                )
            };
            let file = match fs::File::open(path) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(lost("is missing")),
                Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            };
            if file.metadata().map(|m| m.len()).ok() != Some(state.len) {
                return Err(lost("does not match the journal"));
            }
            // Hashed first: only then does a loader that refuses it, or
            // finds no memory for it, say something about the state.
            let mut sum = Sums::over(io::sink());
            io::copy(&mut (&file).take(state.len), &mut sum)
                .with_context(|| format!("reading {}", path.display()))?;
            if sum.finish() != (state.len, state.sha256.clone()) {
                return Err(lost("does not match the journal"));
            }
            // Keep the verified handle and also check what UnRAR consumes
            // in case the snapshot changes in place during the second read.
            let mut file = file;
            io::Seek::rewind(&mut file).with_context(|| format!("reading {}", path.display()))?;
            let mut from = SumsRead {
                from: io::BufReader::new(file),
                len: 0,
                sha: Sha256::new(),
            };
            session
                .load_state(state.len, u64::from(state.dict), &mut from)
                .with_context(|| {
                    format!(
                        "restoring the decoder from {}; nothing was modified",
                        path.display()
                    )
                })?;
            if from.len != state.len || from.sha.finalize()[..] != state.sha256[..] {
                return Err(lost("changed while it was being read"));
            }
            Ok(())
        }

        /// Takes `first` as how the output of `files[i]` begins, or compares
        /// it with what an earlier walk or the journal's point had there.
        fn note_first(&self, i: usize, first: First) -> Result<()> {
            if let Some(state) = &self.state
                && self.cursor(0)[1] == 0
                && needs_state(&self.files, 0) == Some(i)
                && (first.len != state.next_len || first.sha256 != state.next_sha256)
            {
                bail!(
                    "the decoder state the journal names does not decode as it did when it was \
                     saved; the archive will not be modified"
                );
            }
            let mut firsts = self.firsts();
            match firsts.get(&i) {
                Some(known) if *known != first => Err(ReadChanged.into()),
                Some(_) => Ok(()),
                None => {
                    firsts.insert(i, first);
                    Ok(())
                }
            }
        }
    }

    /// Counts and hashes what is written on to `to`.
    struct Sums<W> {
        to: W,
        len: u64,
        sha: Sha256,
    }

    impl<W: Write> Sums<W> {
        fn over(to: W) -> Self {
            Self {
                to,
                len: 0,
                sha: Sha256::new(),
            }
        }

        fn finish(self) -> (u64, Vec<u8>) {
            (self.len, self.sha.finalize().to_vec())
        }
    }

    impl<W: Write> Write for Sums<W> {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            let n = self.to.write(b)?;
            self.sha.update(&b[..n]);
            self.len += n as u64;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.to.flush()
        }
    }

    /// The same for what is read from `from`.
    struct SumsRead<R> {
        from: R,
        len: u64,
        sha: Sha256,
    }

    impl<R: Read> Read for SumsRead<R> {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            let n = self.from.read(b)?;
            self.sha.update(&b[..n]);
            self.len += n as u64;
            Ok(n)
        }
    }

    impl Session {
        /// Goes to where a resumed run starts.
        pub fn begin(&mut self, start: &Start) -> Result<()> {
            self.seek_header(start.offset)
        }

        /// A second handle on `core`'s archive, in front of `files[i]`. The
        /// first waits between two files meanwhile, and the two never run at
        /// the same time, so its turn covers both.
        fn beside(_waiting: &mut Session, core: &Core, i: usize) -> Result<Self> {
            let f = &core.files[i];
            let mode = native::RAR_OM_EXTRACT;
            let password = core.password.as_deref();
            let mut s = Session::open_in(None, &core.storage, f.first, mode, password, i, None)?;
            s.seek_header(f.start - core.storage.parts()[f.first].start)?;
            Ok(s)
        }
    }

    /// UnRAR walking forward through the files.
    struct Reader {
        session: Session,
        /// The header of `files[session.next]` is the one read last.
        read: bool,
        cursor: Option<[u64; 3]>,
    }

    impl Reader {
        /// Makes `files[i]` the file whose header was read last.
        fn seek(&mut self, i: usize, files: &[File]) -> Result<()> {
            if self.read {
                if self.session.next == i {
                    return Ok(());
                }
                self.session.skip()?;
                self.session.next += 1;
                self.read = false;
            }
            self.session.seek(i, files)?;
            self.read = true;
            Ok(())
        }

        /// Decodes `files[i]`, sending its data, then how it ended.
        fn decode(&mut self, i: usize, core: &Core, tx: &SyncSender<Msg>) -> Result<()> {
            self.seek(i, &core.files)?;
            let data = |to| {
                *self
                    .session
                    .shared
                    .data
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = to;
            };
            data(Some(tx.clone()));
            // SAFETY: the handle is open, and nothing else uses it.
            let status = if let Some(cursor) = &mut self.cursor {
                let target = core.files[i].size.min(cursor[1] + core.step());
                // SAFETY: the worker exclusively owns the session and the three cursor words.
                unsafe {
                    native::RARDecodePiece(self.session.handle, target as i64, cursor.as_mut_ptr())
                }
            } else {
                unsafe {
                    native::RARProcessFileW(
                        self.session.handle,
                        native::RAR_TEST,
                        std::ptr::null(),
                        std::ptr::null(),
                    )
                }
            };
            data(None);
            if self.cursor.is_none() {
                self.session.next += 1;
                self.read = false;
            }
            let f = &core.files[i];
            match status {
                native::ERAR_SUCCESS => Ok(()),
                native::ERAR_BAD_DATA
                    if !volumes_read(f, core.storage.parts(), Some(&core.storage)) =>
                {
                    bail!(
                        "part of the file could not be read from its volumes. Check that every \
                         volume is there and can be read, then run the command again"
                    )
                }
                native::ERAR_BAD_DATA => Err(anyhow!(WrongChecksum).context(BadData)),
                native::ERAR_BAD_PASSWORD => Err(WrongPassword.into()),
                s => Err(failure(s, false)),
            }
        }
    }

    /// Decodes `files[i]` of `reader` on a thread of its own, which hands
    /// the reader back.
    struct Decoding {
        rx: Option<Receiver<Msg>>,
        thread: Option<JoinHandle<(Reader, Result<()>)>>,
        got: u64,
        hash: Sha256,
        /// How the output begins, until there is enough of it.
        first: Option<(u64, Sha256)>,
    }

    impl Decoding {
        fn start(mut reader: Reader, core: Arc<Core>, i: usize) -> Result<Self> {
            let f = &core.files[i];
            let first = f.decodes().then(|| (f.size.min(NEXT), Sha256::new()));
            let (tx, rx) = sync_channel(4);
            let thread = thread::Builder::new()
                .name("solid rar".into())
                .spawn(move || {
                    let ended = reader.decode(i, &core, &tx);
                    (reader, ended)
                })
                .context("starting the RAR decoder")?;
            Ok(Self {
                rx: Some(rx),
                thread: Some(thread),
                got: 0,
                hash: Sha256::new(),
                first,
            })
        }

        /// The reader once the file is out, or why it did not come out.
        fn finish(&mut self) -> Result<Reader> {
            // Without the receiver, a decoder still at work stops.
            self.rx = None;
            let thread = self.thread.take().context("the RAR decoder is gone")?;
            let (reader, ended) = thread
                .join()
                .map_err(|_| anyhow!("the RAR decoder crashed"))?;
            ended.map(|()| reader)
        }
    }

    impl Drop for Decoding {
        fn drop(&mut self) {
            // The volumes are closed before the run goes on, which may be to
            // delete them.
            self.rx = None;
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    enum Phase {
        /// In front of `files[next]`, or past the last.
        Boundary,
        /// The same, once the boundary was handed out.
        Entry,
        Continue,
        Data,
    }

    pub struct Walk {
        core: Arc<Core>,
        next: usize,
        phase: Phase,
        /// `None` while a thread decodes with it, and after an error.
        reader: Option<Reader>,
        decoding: Option<Decoding>,
        buf: Vec<u8>,
        at: usize,
        /// The point [`SolidWalker::keep_state`] prepared: in front of which
        /// file, and the decoder's snapshot where one is needed.
        kept: Option<(usize, Option<Inside>)>,
        cursor: [u64; 3],
        snapshot: Vec<u8>,
    }

    impl Walk {
        fn new(core: Arc<Core>) -> Result<Self> {
            // Changes a volume between the check pass and the extraction in
            // the test suite, as another program might.
            if core.checked.load(Ordering::Relaxed) {
                flip_after_open(&core.storage);
            }
            let session = core.session()?;
            Ok(Self {
                core,
                next: 0,
                phase: Phase::Boundary,
                reader: Some(Reader {
                    session,
                    read: false,
                    cursor: None,
                }),
                decoding: None,
                buf: Vec::new(),
                at: 0,
                kept: None,
                cursor: [0; 3],
                snapshot: Vec::new(),
            })
        }

        fn gone() -> anyhow::Error {
            anyhow!("the RAR decoder stopped at an earlier error")
        }

        /// The entry `files[next]`, whose data follows if it has any.
        fn entry(&mut self) -> Result<Event<'static>> {
            let i = self.next;
            let item = self.core.items[i].clone();
            let f = &self.core.files[i];
            self.cursor = self.core.cursor(i);
            let mut link = None;
            self.phase = Phase::Boundary;
            match item.kind {
                Kind::File => {
                    self.phase = Phase::Data;
                    // Nothing to decode, and no checksum of nothing to
                    // compare: UnRAR steps over it later, as over a folder.
                    if f.decodes() || f.size > 0 {
                        let mut reader = self.reader.take().ok_or_else(Self::gone)?;
                        reader.cursor = self.core.pieces(i).then_some(self.cursor);
                        self.decoding = Some(Decoding::start(reader, self.core.clone(), i)?);
                    }
                }
                Kind::Symlink => {
                    let Some(Symlink::Named(target)) = f.symlink() else {
                        bail!("'{}' is not a symbolic link", f.name);
                    };
                    link = Some(target);
                    self.next += 1;
                }
                Kind::Dir => self.next += 1,
                Kind::HardLink(_) => bail!("'{}' is a hard link", f.name),
            }
            Ok(Event::Entry {
                item,
                link,
                done: self.cursor[1],
            })
        }

        /// More of the open file's data in `buf`, or `false` once all of it
        /// is out and its checksum passed.
        fn more(&mut self) -> Result<bool> {
            let i = self.next;
            let f = &self.core.files[i];
            let Some(d) = &mut self.decoding else {
                return Ok(false);
            };
            if let Some(Ok(Msg::Data(data))) = d.rx.as_ref().map(Receiver::recv) {
                if self.core.pieces(i) {
                    d.hash.update(&data);
                }
                d.got += data.len() as u64;
                if d.got > f.size - self.cursor[1] {
                    bail!(
                        "UnRAR handed out more of the file than the {} bytes its header records, \
                         so the archive did not read as it did when it was checked",
                        f.size
                    );
                }
                if let Some((left, sha)) = &mut d.first {
                    let n = (*left).min(data.len() as u64);
                    sha.update(&data[..n as usize]);
                    *left -= n;
                }
                self.buf = data;
                self.at = 0;
                return Ok(true);
            }
            // UnRAR compared the checksum. That the length is right is only
            // compared here.
            let mut reader = d.finish()?;
            let before = self.cursor;
            if let Some(end) = reader.cursor.take() {
                let finished = end[1] == f.size;
                if end[0] <= before[0]
                    || end[0] > f.pieces[0].1
                    || finished != (end[0] == f.pieces[0].1)
                    || end[1] != before[1] + d.got
                    || end[1] < f.size.min(before[1] + self.core.step())
                    || (finished && Some(end[2] as u32) != f.crc)
                {
                    bail!("inconsistent solid RAR block boundary");
                }
                self.snapshot.clear();
                if finished {
                    // RAR_SKIP would decode the whole solid member again.
                    if let Some(next) = self.core.files.get(i + 1) {
                        reader.session.seek_header(next.start)?;
                        reader.session.next = i + 1;
                        reader.read = false;
                    }
                } else {
                    reader.session.save_state(&mut self.snapshot)?;
                    // Rehearse every continuation on a fresh handle. This also
                    // tests the dictionary inherited by the following file.
                    let mut next = Reader {
                        session: Session::beside(&mut reader.session, &self.core, i)?,
                        read: false,
                        cursor: None,
                    };
                    next.seek(i, &self.core.files)?;
                    next.session.load_state(
                        self.snapshot.len() as u64,
                        window(&self.core.files),
                        &mut self.snapshot.as_slice(),
                    )?;
                    let mut roundtrip = Sums::over(io::sink());
                    next.session.save_state(&mut roundtrip)?;
                    if roundtrip.finish()
                        != (
                            self.snapshot.len() as u64,
                            Sha256::digest(&self.snapshot).to_vec(),
                        )
                    {
                        bail!("solid RAR block state did not round trip");
                    }
                    reader = next;
                    self.phase = Phase::Continue;
                }
                let cut = Cut {
                    end,
                    hash: d.hash.clone().finalize().to_vec(),
                    state: Sha256::digest(&self.snapshot).to_vec(),
                };
                if i == 0
                    && before[1] > 0
                    && before == self.core.cursor(i)
                    && let Some(state) = &self.core.state
                    && (state.next_len != d.got || state.next_sha256 != cut.hash)
                {
                    bail!("solid RAR continuation differs from the checkpoint");
                }
                let mut cuts = self
                    .core
                    .cuts
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let key = (i, before[1]);
                if let Some(expected) = cuts.get(&key) {
                    if expected != &cut {
                        return Err(ReadChanged.into());
                    }
                } else {
                    if cuts.len() >= 100_000 || self.core.checked.load(Ordering::Relaxed) {
                        bail!("unverified solid RAR cut");
                    }
                    cuts.insert(key, cut);
                }
                self.cursor = end;
            } else if d.got != f.size {
                bail!(
                    "UnRAR ended the file after {} of the {} bytes its header records, without \
                     an error, so part of it could not be read",
                    d.got,
                    f.size
                );
            }
            self.reader = Some(reader);
            if before[1] == 0
                && let Some((_, sha)) = d.first.take()
            {
                let first = First {
                    len: f.size.min(NEXT),
                    sha256: sha.finalize().to_vec(),
                };
                self.core.note_first(i, first)?;
            }
            self.decoding = None;
            Ok(false)
        }

        /// Whether the snapshot at `path` is what the running decoder wrote,
        /// `saved` by length and SHA-256, and restores to a decoder that
        /// saves the same bytes and decodes `files[i]` as the check pass did.
        fn restores(
            &mut self,
            path: &std::path::Path,
            saved: &(u64, Vec<u8>),
            dict: u64,
            i: usize,
            expected: &First,
        ) -> Result<bool> {
            let reader = self.reader.as_mut().ok_or_else(Self::gone)?;
            let mut second = Reader {
                session: Session::beside(&mut reader.session, &self.core, i)?,
                read: false,
                cursor: None,
            };
            second.seek(i, &self.core.files)?;
            let mut from = SumsRead {
                from: io::BufReader::new(fs::File::open(path)?),
                len: 0,
                sha: Sha256::new(),
            };
            // The decoder reads exactly the advertised bytes. A longer
            // snapshot would be rejected on resume, even with a valid prefix.
            if from.from.get_ref().metadata()?.len() != saved.0 {
                return Ok(false);
            }
            second.session.load_state(saved.0, dict, &mut from)?;
            if from.read(&mut [0])? != 0 || (from.len, from.sha.finalize().to_vec()) != *saved {
                return Ok(false);
            }
            let mut again = Sums::over(io::sink());
            second.session.save_state(&mut again)?;
            if again.finish() != *saved {
                return Ok(false);
            }
            let mut d = Decoding::start(second, self.core.clone(), i)?;
            let (mut left, mut sha) = d.first.take().context("a file that is not decoded")?;
            while let Some(Ok(Msg::Data(data))) = d.rx.as_ref().map(Receiver::recv) {
                let n = left.min(data.len() as u64);
                sha.update(&data[..n as usize]);
                left -= n;
                // What follows is not needed. An empty file still has to end
                // well, and one this short is decoded to its end.
                if left == 0 && self.core.files[i].size > NEXT {
                    return Ok(sha.finalize()[..] == expected.sha256[..]);
                }
            }
            Ok(d.finish().is_ok() && left == 0 && sha.finalize()[..] == expected.sha256[..])
        }
    }

    impl SolidWalker for Walk {
        fn next(&mut self, max: usize) -> Result<Event<'_>> {
            loop {
                match self.phase {
                    Phase::Boundary if self.next == self.core.files.len() => {
                        self.core.checked.store(true, Ordering::Relaxed);
                        return Ok(Event::End);
                    }
                    Phase::Boundary => {
                        self.phase = Phase::Entry;
                        if self.next > 0 {
                            return Ok(Event::Point);
                        }
                    }
                    Phase::Entry => return self.entry(),
                    Phase::Continue => {
                        let mut reader = self.reader.take().ok_or_else(Self::gone)?;
                        reader.cursor = Some(self.cursor);
                        self.decoding =
                            Some(Decoding::start(reader, self.core.clone(), self.next)?);
                        self.phase = Phase::Data;
                    }
                    Phase::Data if self.at < self.buf.len() => {
                        let from = self.at;
                        self.at = self.buf.len().min(from.saturating_add(max.max(1)));
                        return Ok(Event::Data(&self.buf[from..self.at]));
                    }
                    Phase::Data => {
                        let i = self.next;
                        let what = |c: &Core| format!("extracting '{}'", c.items[i].path.display());
                        if !self.more().with_context(|| what(&self.core))? {
                            if matches!(self.phase, Phase::Continue) {
                                return Ok(Event::Point);
                            }
                            self.next += 1;
                            self.phase = Phase::Boundary;
                            return Ok(Event::FileEnd);
                        }
                    }
                }
            }
        }

        fn point(&self) -> Result<Resume> {
            let (i, inside) = self
                .kept
                .clone()
                .ok_or_else(|| anyhow!("a point in a solid RAR was taken without its state"))?;
            let f = &self.core.files[i];
            let offset = f.start - self.core.storage.parts()[f.first].start;
            let mid = matches!(self.phase, Phase::Continue);
            let [packed, written, crc] = if mid { self.cursor } else { [0; 3] };
            let at = if mid {
                TarAt::File {
                    path: self.core.items[i].path.clone(),
                    size: f.size,
                    mode: f.mode,
                    mtime: None,
                    mtime_nanos: 0,
                    data_start: f.pieces[0].0,
                }
            } else {
                TarAt::Boundary
            };
            Ok(Resume {
                member: None,
                unit: self.core.unit,
                written,
                bit: (if mid { f.pieces[0].0 + packed } else { f.start })
                    .checked_mul(8)
                    .context("an offset in a RAR archive")?,
                crc: crc as u32,
                stream: Some(Box::new(StreamPoint {
                    kind: CodecKind::Rar,
                    member_start: false,
                    member_crc: 0,
                    member_len: 0,
                    window: Vec::new(),
                    block: 0,
                    level: None,
                    combined_crc: None,
                    tar_pos: if mid { f.start } else { 0 },
                    at,
                    inside,
                    rar: Some(self.core.record.at(f.first, offset)),
                })),
            })
        }

        fn point_byte(&self) -> Option<u64> {
            self.core.files.get(self.next).map(|f| f.start)
        }

        fn frees_no_more(&self) -> bool {
            !self.core.points
        }

        fn keep_state(&mut self, keep: Keep<'_>) -> Result<bool> {
            self.kept = None;
            let Some(keep) = keep else {
                return Ok(false);
            };
            let i = self.next;
            if matches!(self.phase, Phase::Continue) {
                let cuts = self
                    .core
                    .cuts
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let next = cuts
                    .get(&(i, self.cursor[1]))
                    .context("missing verified solid RAR continuation")?;
                let (slot, path) = keep.keep_from(&mut |to| Ok(to.write_all(&self.snapshot)?))?;
                let state = Inside {
                    out: 0,
                    check: 0,
                    dict: window(&self.core.files) as u32,
                    xxh64: Vec::new(),
                    slot,
                    len: self.snapshot.len() as u64,
                    sha256: Sha256::digest(&self.snapshot).to_vec(),
                    next_len: next.end[1] - self.cursor[1],
                    next_sha256: next.hash.clone(),
                    state_file: None,
                };
                if !crate::journal::Journal::matches_state(&path, &state) {
                    bail!("solid RAR block snapshot readback failed");
                }
                self.kept = Some((i, Some(state)));
                return Ok(true);
            }
            let needed = needs_state(&self.core.files, i);
            if needed.is_some() && !self.core.points {
                return Ok(false);
            }
            // UnRAR reads the header of the next file now. Those it stepped
            // over later, and the end header of the volume before, will lie
            // before the point.
            let reader = self.reader.as_mut().ok_or_else(Self::gone)?;
            reader.seek(i, &self.core.files)?;
            let Some(next) = needed else {
                self.kept = Some((i, None));
                return Ok(true);
            };
            let Some(expected) = self.core.firsts().get(&next).cloned() else {
                return Ok(false);
            };
            let dict = window(&self.core.files);
            let mut saved = None;
            let (slot, path) = keep.keep_from(&mut |to| {
                let mut to = Sums::over(to);
                reader.session.save_state(&mut to)?;
                saved = Some(to.finish());
                Ok(())
            })?;
            let saved = saved.context("the decoder's state was not written")?;
            // A failed trial decode can also mean the next file changed
            // since the check pass. Keep the previous point in force.
            let checked = self.restores(&path, &saved, dict, next, &expected);
            if !matches!(checked, Ok(true)) {
                let _ = fs::remove_file(&path);
                let why = format!(
                    "could not verify the RAR decoder snapshot in {} for '{}'. No more archive \
                     bytes were freed. Check the disk and run the same command again",
                    path.display(),
                    self.core.items[next].path.display()
                );
                checked.context(why.clone())?;
                bail!(why);
            }
            self.kept = Some((
                i,
                Some(Inside {
                    out: 0,
                    check: 0,
                    dict: u32::try_from(dict).context("the dictionary's size")?,
                    xxh64: Vec::new(),
                    slot,
                    len: saved.0,
                    sha256: saved.1,
                    next_len: expected.len,
                    next_sha256: expected.sha256,
                    state_file: None,
                }),
            ));
            Ok(true)
        }
    }
}

#[cfg(not(rar_snapshot))]
mod stub {
    use super::super::Session;
    use super::*;
    use crate::archive::{SolidStream, SolidWalker};

    /// Never made: [`refusal`] and [`Start::of`] refuse every archive in
    /// this build.
    pub enum Solid {}

    impl Solid {
        pub(super) fn new(
            _: &Arc<Storage>,
            _: &Arc<Vec<File>>,
            _: &Unit,
            _: Record,
            _: Option<&str>,
            _: bool,
            _: Option<Inside>,
        ) -> Result<Self> {
            bail!("this build cannot free a solid RAR as it is extracted")
        }

        pub fn start(&self) -> Option<Start> {
            match *self {}
        }

        pub fn session(&self) -> Result<Session> {
            match *self {}
        }

        pub fn check(&self) -> Result<()> {
            match *self {}
        }
    }

    impl SolidStream for Solid {
        fn profile(&self) -> &Profile {
            match *self {}
        }

        fn walk(&self, _: Option<&Resume>) -> Result<Box<dyn SolidWalker>> {
            match *self {}
        }
    }

    impl Session {
        pub fn begin(&mut self, _: &Start) -> Result<()> {
            bail!("this build cannot resume inside a solid RAR")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A file whose header is at `start`, `size` long once decoded.
    fn file(start: u64, size: u64, solid: bool, stored: bool) -> File {
        File {
            first: 0,
            last: 0,
            start,
            pieces: vec![(start + 10, 5)],
            name: "a".into(),
            rar5: true,
            dir: false,
            size,
            encrypted: false,
            check: None,
            link: false,
            redirect: None,
            solid,
            stored,
            crc: Some(1),
            crc_each: true,
            summed: true,
            dict: 128 << 10,
            known: true,
            rar7: false,
            mode: None,
            mtime: None,
        }
    }

    fn items(files: &[File]) -> Vec<Item> {
        let of = |f: &File| Item {
            path: PathBuf::from("a"),
            size: f.size,
            kind: match f.dir {
                true => Kind::Dir,
                false => Kind::File,
            },
            mode: None,
            mtime: None,
        };
        files.iter().map(of).collect()
    }

    /// Only a file that is decompressed starts the decoder over. A stored
    /// one or a folder with the solid flag off leaves it as it is, and the
    /// solid file behind it still needs it.
    #[test]
    fn a_stored_file_does_not_start_the_decoder_over() {
        let folder = File {
            dir: true,
            ..file(500, 0, false, false)
        };
        let files = [
            file(100, 9, false, false),
            file(200, 9, true, false),
            file(300, 9, false, true),
            folder,
            // An empty file can hold the tables the next one uses.
            file(600, 0, true, false),
            file(700, 9, false, true),
            file(800, 9, false, false),
            file(900, 9, true, true),
            file(1000, 9, false, true),
        ];
        let needed: Vec<_> = (0..files.len()).map(|i| needs_state(&files, i)).collect();
        let none = None;
        assert_eq!(
            needed,
            [
                none,
                Some(1),
                Some(4),
                Some(4),
                Some(4),
                none,
                none,
                none,
                none
            ]
        );
    }

    /// The plan counts the most output between two places a point can be
    /// taken, and two snapshots only where one can be needed.
    #[test]
    fn the_space_plan_follows_the_points() {
        const MIB: u64 = 1 << 20;
        let files = [
            file(100, 4 * MIB, false, false),
            file(MIB, 9 * MIB, true, false),
            file(2 * MIB, 4 * MIB, false, false),
            file(3 * MIB, 1, true, true),
        ];
        let items = items(&files);
        let p = profile(&files, &items, 100, true);
        assert_eq!(p.files, 17 * MIB + 4096);
        assert_eq!(p.gap, 9 * MIB);
        assert_eq!(p.lead, i128::from(17 * MIB - (3 * MIB - 100)));
        assert_eq!(p.side, 3 * (MIN_WINDOW + STATE_MARGIN));
        // Without room for a second window, only the places that need no
        // state are left: in front of the third file and behind it.
        let p = profile(&files, &items, 100, false);
        assert_eq!((p.gap, p.side), (13 * MIB, 0));
        // And with none of those, all of it.
        let p = profile(&files[..2], &items[..2], 100, false);
        assert_eq!((p.gap, p.files), (13 * MIB, 13 * MIB));
        // Nothing to save where every file starts over.
        let alone = [file(100, 9, false, false), file(200, 9, false, false)];
        assert_eq!(profile(&alone, &items[..2], 100, true).side, 0);
    }
}
