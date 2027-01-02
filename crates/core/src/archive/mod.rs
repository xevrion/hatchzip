//! What the engine needs from an archive format: the archive split into
//! units, byte ranges that can be truncated away once every file in them is
//! safely on disk, and a way to decode one unit.

pub(crate) mod accounted;
mod ar;
pub(crate) mod bound_volume;
pub(crate) mod iso;
pub mod lzma2;
#[cfg(all(test, lzma_snapshot))]
mod lzma2_snapshot_tests;

/// The workspace builds the patched lzma-rust2 (vendor/lzma-rust2), so the
/// snapshot code and its tests are compiled in. Without this, a build script
/// that stopped seeing the patched copy would quietly drop the tests above
/// and leave one-block .tar.xz refused in place.
#[cfg(test)]
#[test]
fn the_workspace_builds_the_patched_lzma_rust2() {
    // Through `black_box`, since the value is fixed when the test is built.
    assert!(
        std::hint::black_box(cfg!(lzma_snapshot)),
        "cfg(lzma_snapshot) is off: crates/core/build.rs did not see the patched lzma-rust2"
    );
}
/// The same for the patched ruzstd (vendor/ruzstd): without it a one-frame
/// .tar.zst would be refused in place and `zstd_snapshot_tests` left out.
#[cfg(test)]
#[test]
fn the_workspace_builds_the_patched_ruzstd() {
    assert!(
        std::hint::black_box(cfg!(zstd_snapshot)),
        "cfg(zstd_snapshot) is off: crates/core/build.rs did not see the patched ruzstd"
    );
}
/// The same for the patched UnRAR (vendor/unrar-ng-sys): without it
/// `rar::snapshot` and its tests would be left out.
#[cfg(all(test, feature = "rar"))]
#[test]
fn the_workspace_builds_the_patched_unrar() {
    assert!(
        std::hint::black_box(cfg!(rar_snapshot)),
        "cfg(rar_snapshot) is off: crates/core/build.rs did not see the patched unrar-ng-sys"
    );
}
/// How long a zstd frame's saved XXH64 state is, for the journal's tests.
#[cfg(test)]
pub(crate) fn tarzst_xxh64_len() -> usize {
    tarzst::xxh64_saved_len()
}
#[cfg(feature = "dmg")]
mod disk_image;
#[cfg(feature = "dmg")]
mod dmg;
pub mod names;
#[cfg(feature = "rar")]
mod rar;
pub(crate) mod rar_volumes;
mod raw;
pub mod resumable;
mod rpm;
pub(crate) mod sevenz;
mod sevenz_bcj2;
mod sevenz_filter;
mod sevenz_walk;
pub mod storage;
pub(crate) mod tar;
mod tarbz2;
pub mod targz;
pub mod tarxz;
pub mod tarzst;
mod udf;
mod xz;
mod zip;
pub use zip::edit;
#[cfg(all(test, zstd_snapshot))]
mod zstd_snapshot_tests;

#[cfg(all(feature = "rar", rar_snapshot))]
#[doc(hidden)]
pub use rar::snapshot::fuzz_restore as fuzz_rar_restore;
pub use sevenz_walk::{ReadChanged, WrongLength};
pub(crate) use zip::read_back as read_back_zip;
pub(crate) use zip::zip_password_bytes;

use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result, bail};

use crate::journal::Resume;
use crate::platform;
use storage::{Storage, Tail};
use targz::Event;
use targz::Profile;

/// An archive that is one compressed stream, decodable only from the front:
/// everything it holds is inside one decode pass, so instead of units
/// extracted from the end, the whole archive is one unit extracted front to
/// back, and the engine frees the compressed bytes behind the decoder. See
/// `targz` and `tarxz`.
pub trait SolidStream: Send + Sync {
    /// What a scan measured about the output: see [`targz::Profile`].
    fn profile(&self) -> &targz::Profile;
    /// Walks the archive from `from`, or from its start. The box outlives
    /// the cloneable handle it came from, but not the archive's `Storage`:
    /// its reader holds the first volume weakly, and reads fail once the
    /// storage is gone.
    fn walk(&self, from: Option<&Resume>) -> Result<Box<dyn SolidWalker>>;
    /// Whether every checksum of the walk from the point it was opened at
    /// passed before anything was touched. A compressed tar's did, in the
    /// scan that measured its profile. One that says no is walked once
    /// more by the engine, writing nothing, before any of its bytes are
    /// freed.
    fn verified(&self) -> bool {
        true
    }
    /// [`Self::walk`] for a run that frees the archive as it goes. A
    /// stream may decode differently there: a one-frame zstd stream decodes
    /// with a decoder whose state can be saved inside the frame.
    fn walk_freeing(&self, from: Option<&Resume>) -> Result<Box<dyn SolidWalker>> {
        self.walk(from)
    }
    /// [`Self::verified`] for [`Self::walk_freeing`]'s walk.
    fn verified_freeing(&self) -> bool {
        self.verified()
    }
    /// The first archive byte a walk's points may free, if not the unit's
    /// start: what lies before it is freed only when the unit commits.
    fn punch_floor(&self) -> Option<u64> {
        None
    }
    /// The least output between two points, where the engine's own step is
    /// smaller: a RAR's snapshots hold its whole dictionary, and are not to
    /// write more than the output itself.
    fn step(&self) -> u64 {
        0
    }
    /// How many bytes at the front of each volume its points never free. A
    /// RAR volume opens only with its own first headers in place.
    fn heads(&self) -> &[u64] {
        &[]
    }
    /// A solid RAR keeps its volume identities through the last deletion,
    /// including when it fit without ever taking a point.
    fn rar_volumes(&self) -> Option<&rar_volumes::Volumes> {
        None
    }
    /// Finish partially freed ranges only after a writable extraction starts.
    fn finish_punches(&self, _before: &rar_volumes::Volumes) -> Result<()> {
        Ok(())
    }
    /// What a point adds to the journal at most, besides what a gzip point
    /// takes: see `engine::Job::journal_bound`.
    fn point_bound(&self, _step: u64, _overlap: u64) -> u64 {
        0
    }
}

/// The walk a [`SolidStream`] produces: the tar's events and, at the
/// [`Event::Point`] ones, how decoding can restart.
pub trait SolidWalker {
    /// The next event. `Data` is at most `max` bytes, borrowed until the
    /// next call.
    fn next(&mut self, max: usize) -> Result<Event<'_>>;
    /// The resume point at the `Point` event just returned. Its `unit` is
    /// left for the engine to fill in.
    fn point(&self) -> Result<Resume>;
    /// The archive byte a resume point here would restart in. Cheap: for
    /// measuring only.
    fn point_byte(&self) -> Option<u64>;
    /// Called at a `Point` event before [`Self::point`], when the engine
    /// would journal it; says whether it may. A walk whose point needs a
    /// decoder state saved (inside an xz block) hands the state to `keep`,
    /// which writes and flushes it to the snapshot file the journal does
    /// not name yet and returns which file and what it read back from it.
    /// The walk then checks that a decoder restored from what was read back
    /// decodes on as its own does, and the point it returns names that
    /// file. Such a point is not taken when `keep` is `None` (nothing is
    /// freed, so a crash can start over from what the archive still holds)
    /// or when the check fails. Every other point needs nothing saved and
    /// may always be taken.
    fn keep_state(&mut self, _keep: Keep<'_>) -> Result<bool> {
        Ok(true)
    }
    /// A resume with less memory may have room for only one decoder.
    /// The rest of the output then has to fit without another snapshot.
    fn frees_no_more(&self) -> bool {
        false
    }
    /// What the walk passed over so far that no event told of.
    fn notes(&self) -> accounted::Notes {
        accounted::Notes::UNKNOWN
    }
    /// Has the walk itself stop with [`OverBudget`] once everything it
    /// decoded, events or not, passes `budget`'s bytes or its deadline. A
    /// tar's skipped entries, dropped headers and trailer are decoded with
    /// no event to count them by.
    fn limit(&mut self, _budget: storage::Budget) {}
}

/// What writes a decoder state for [`SolidWalker::keep_state`], if a state
/// may be kept at all.
pub type Keep<'a> = Option<&'a mut dyn StateFile>;

/// The snapshot file the journal does not name yet.
pub trait StateFile {
    /// Writes and flushes `state` to it, and reads it back.
    fn keep(&mut self, state: &[u8]) -> Result<Kept>;

    /// [`Self::keep`] for a state too large to hold in memory twice: `write`
    /// writes it piece by piece. Returns which file it is and where, for the
    /// walk to read back itself.
    fn keep_from(&mut self, write: StateWriter<'_>) -> Result<(u8, PathBuf)>;
}

/// What writes a decoder's state to the file it is given.
pub type StateWriter<'a> = &'a mut dyn FnMut(&mut dyn io::Write) -> Result<()>;

/// What [`SolidWalker::keep_state`]'s `keep` wrote: the snapshot file (0 or
/// 1, an index into `journal::Paths::state`) and its bytes as read back
/// from the disk after the flush.
pub struct Kept {
    pub slot: u8,
    pub read_back: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// The link target is the item's data.
    Symlink,
    /// Hard links point at an earlier entry, which is extracted later than
    /// the link when going from the end, so they are made at the very end.
    HardLink(PathBuf),
    /// An independent file made from an earlier entry after it is committed.
    FileCopy(PathBuf),
}

#[derive(Clone, Debug)]
pub struct Item {
    pub path: PathBuf,
    pub size: u64,
    pub kind: Kind,
    pub mode: Option<u32>,
    pub mtime: Option<SystemTime>,
}

#[derive(Clone)]
pub struct Unit {
    /// Where the unit's bytes begin. Once it is committed the archive is
    /// truncated to this offset.
    pub start: u64,
    /// The format's own handle for the unit: a ZIP entry index, a 7z block.
    pub key: usize,
    pub items: Vec<Item>,
    /// Decoding it needs the archive's password.
    pub encrypted: bool,
}

/// The archive is encrypted and nothing can be read without its password.
/// Front ends look for this error to ask for one.
#[derive(Debug)]
pub struct PasswordNeeded;

impl std::fmt::Display for PasswordNeeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this archive is password protected")
    }
}

impl std::error::Error for PasswordNeeded {}

/// A pass over a compressed tar went past the [`storage::Budget`] its front
/// end set.
#[derive(Debug)]
pub struct OverBudget;

impl std::fmt::Display for OverBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this archive holds more than this view lists")
    }
}

impl std::error::Error for OverBudget {}

/// The password doesn't open the archive.
#[derive(Debug)]
pub struct WrongPassword;

impl std::fmt::Display for WrongPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("incorrect password")
    }
}

impl std::error::Error for WrongPassword {}

/// A volume is missing from the sequence. Front ends can name the expected
/// part without parsing the diagnostic.
#[derive(Debug)]
pub struct MissingVolume {
    pub expected: PathBuf,
    /// The archive was handed over open as one file, and its headers say
    /// the set goes on in `expected`: it is the first volume of a set, not
    /// a set with a gap. A front end that opens sets through their folder
    /// can say to pick a later volume.
    pub goes_on: bool,
    /// What to say in place of the general advice, where the check that
    /// found the gap knows more about it.
    why: Option<String>,
}

impl MissingVolume {
    pub(crate) fn new(expected: PathBuf) -> Self {
        Self {
            expected,
            goes_on: false,
            why: None,
        }
    }

    pub(crate) fn because(expected: PathBuf, why: String) -> Self {
        Self {
            expected,
            goes_on: false,
            why: Some(why),
        }
    }
}

impl std::fmt::Display for MissingVolume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.why {
            Some(why) => f.write_str(why),
            None => write!(
                f,
                "{} is missing. Put every volume in one folder and try again. Nothing was modified",
                self.expected.display()
            ),
        }
    }
}

impl std::error::Error for MissingVolume {}

/// The archive's data ends before the index its headers point at, or
/// before an end record that names it: a file cut short, or a split set
/// whose later parts are not among those found. Its message is the format's
/// own. Damage of any other kind is not this, so it gets no advice about
/// parts kept elsewhere.
#[derive(Debug)]
pub struct CutShort(pub String);

impl std::fmt::Display for CutShort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CutShort {}

/// Whether `error` says the archive's data ended early: a [`CutShort`],
/// also inside a [`Damaged`] or [`DamagedData`], which hold their cause
/// rather than chain it, or a read that met the end of the data before it
/// was done.
pub fn reads_cut_short(error: &anyhow::Error) -> bool {
    error.is::<CutShort>()
        || error
            .downcast_ref::<DamagedData>()
            .is_some_and(|d| reads_cut_short(&d.error))
        || error
            .downcast_ref::<Damaged>()
            .is_some_and(|d| reads_cut_short(&d.0))
        || error.chain().any(|e| {
            e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::UnexpectedEof)
        })
}

/// A split set whose names don't say how many parts it has (`.7z.001`)
/// did not read whole from the parts found, so it may go on in a part
/// that is somewhere else. Added as context to the reason it did not read,
/// which may be damage instead.
#[derive(Debug)]
pub struct PartsEndEarly {
    /// The part after the last one found, by name, next to the first part.
    pub next: PathBuf,
}

impl std::fmt::Display for PartsEndEarly {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} was not found next to the first part or next to a part given. If the archive \
             has more parts, give the path of the next one too. Nothing was modified",
            match self.next.file_name() {
                Some(name) => name.to_string_lossy(),
                None => self.next.to_string_lossy(),
            }
        )
    }
}

/// A file named like a part of the set starts where the archive's own data
/// has already ended. The set is whole without it, so no advice about more
/// parts goes with this.
#[derive(Debug)]
pub struct StrayVolume {
    pub path: PathBuf,
    pub first: PathBuf,
    /// Found holding something other than zeros after a tar's end.
    pub data_after_end: bool,
}

impl std::fmt::Display for StrayVolume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let why = match self.data_after_end {
            true => "it holds data after the tar's end",
            false => "the archive ends before it",
        };
        write!(
            f,
            "{} is named as a part of {}, but {why}, so it belongs to something else. Move it \
             away and try again. Nothing was modified",
            self.path.display(),
            self.first.display()
        )
    }
}

impl std::error::Error for StrayVolume {}

/// A paused extraction of selected volumes needs a volume at a new location.
#[derive(Debug)]
pub struct MovedVolume {
    pub expected: PathBuf,
}

impl std::fmt::Display for MovedVolume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} is missing and still holds remaining archive data. Reconnect the drive or return the original volume to continue",
            self.expected.display()
        )
    }
}

impl std::error::Error for MovedVolume {}

/// The archive is damaged, found while opening it and before anything was
/// touched. Front ends look for this error to report damage as such.
#[derive(Debug)]
pub struct Damaged(pub anyhow::Error);

impl std::fmt::Display for Damaged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for Damaged {}

impl Damaged {
    /// What stopped a compressed tar's scan, as damage unless it was the
    /// front end's own [`OverBudget`], which says nothing of the archive.
    pub(crate) fn unless_over_budget(e: anyhow::Error) -> anyhow::Error {
        if e.is::<OverBudget>() {
            e
        } else {
            anyhow::Error::new(Self(e))
        }
    }
}

/// An entry's name, or the names together, can't be extracted here: a name
/// outside the destination, one this system can't create, one listed twice,
/// or a file where a folder must be. Found while opening, before anything
/// was touched. With names read in another encoding, this is the reading
/// that fails, so the app says so instead of showing the error. The second
/// field is what a ZIP's names without the UTF-8 flag were read as, when it
/// has any, so the app can offer another reading.
#[derive(Debug)]
pub struct NameRefused(pub anyhow::Error, pub Option<names::NameEncoding>);

/// Marker inside [`NameRefused`] meaning every invalid component in the
/// refused path ends in a trailing space or dot that replacing with `_` would
/// clear. Front ends that offer an option for that (such as the CLI's
/// `--rename-trailing`) check [`NameRefused::trailing_hint`] and add their own
/// guidance, keeping core error text free of CLI flags.
#[derive(Debug)]
pub struct TrailingName(pub anyhow::Error);

impl std::fmt::Display for TrailingName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for TrailingName {}

impl NameRefused {
    /// `error` with `names` noted as the reading, if it is a refusal that
    /// doesn't say one yet.
    pub(crate) fn noting(
        error: anyhow::Error,
        names: Option<names::NameEncoding>,
    ) -> anyhow::Error {
        match error.downcast::<Self>() {
            Ok(Self(error, read)) => Self(error, read.or(names)).into(),
            Err(error) => error,
        }
    }

    /// Whether replacing trailing spaces and dots with `_` would clear every
    /// invalid component of the refused entry.
    pub fn trailing_hint(&self) -> bool {
        self.0.is::<TrailingName>()
    }
}

impl std::fmt::Display for NameRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for NameRefused {}

/// An entry's data does not decode, or decodes to something other than what
/// the archive records for it. Unlike [`Damaged`], this is found while the
/// entry is extracted, when part of the archive may already be gone. Only a
/// unit its format vouches for ([`Format::damage_proof`]) gets this error,
/// and a run allowed to ([`crate::session::skip_damaged`]) saves what decoded
/// and goes on. It prints as the error it holds.
#[derive(Debug)]
pub struct DamagedData {
    pub error: anyhow::Error,
    pub fault: Fault,
}

impl DamagedData {
    /// The decoder could not go on, or what came out is not as long as the
    /// archive records.
    pub(crate) fn because(why: &'static str) -> anyhow::Error {
        Self::of(anyhow::anyhow!(why), Fault::Decode)
    }

    /// Everything decoded, to something other than the checksum says.
    pub(crate) fn checksum(why: &'static str) -> anyhow::Error {
        Self::of(anyhow::anyhow!(why), Fault::Checksum)
    }

    pub(crate) fn of(error: anyhow::Error, fault: Fault) -> anyhow::Error {
        Self { error, fault }.into()
    }
}

impl std::fmt::Display for DamagedData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.error)
    }
}

impl std::error::Error for DamagedData {}

/// The parts of a split set that hold the bytes of a unit found damaged:
/// its compressed data, and the headers in front of it. Where they lie in
/// one part, the damage is in that part. Where they reach across several,
/// nothing tells which of them holds it: a checksum covers the whole entry,
/// and a decoder that fails says nothing of where in its input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DamagedParts {
    /// The parts' file names, first to last.
    pub names: Vec<String>,
    /// The first of them, counted from 1.
    pub first: usize,
    /// How many parts the set has.
    pub of: usize,
}

impl DamagedParts {
    /// Whether the damage lies in one part.
    pub fn pinned(&self) -> bool {
        self.names.len() == 1
    }

    /// The last of them, counted from 1.
    pub fn last(&self) -> usize {
        self.first + self.names.len().saturating_sub(1)
    }

    /// Whether the data reaches across every part of a set of more than
    /// two, as a compressed tar's or a solid RAR's does: naming them says
    /// no more than "the set".
    pub fn whole_set(&self) -> bool {
        self.of > 2 && self.names.len() == self.of
    }
}

impl std::fmt::Display for DamagedParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.whole_set() {
            return write!(
                f,
                "the damaged data could be in any of the set's {} parts, which it reaches across",
                self.of
            );
        }
        match self.names.as_slice() {
            [one] => write!(
                f,
                "the damaged data is in part {} of {}, {one}",
                self.first, self.of
            ),
            [first, .., last] => write!(
                f,
                "the damaged data is in parts {} to {} of {}, {first} to {last}, which it \
                 reaches across; which of them holds the damage cannot be told",
                self.first,
                self.last(),
                self.of
            ),
            [] => Ok(()),
        }
    }
}

impl std::error::Error for DamagedParts {}

/// Entries that failed to verify, found before anything was touched, with
/// the parts of a split set that hold the damaged ones: each only once,
/// first part first. Empty for an archive in one file. It prints as the
/// list of what failed.
#[derive(Debug)]
pub struct DamageFound {
    pub message: String,
    pub parts: Vec<DamagedParts>,
}

impl std::fmt::Display for DamageFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DamageFound {}

/// How an entry's data turned out to be damaged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The decoder read the entry to its end without a fault, and only the
    /// checksum of what came out is wrong. The decoder is as it would be
    /// after any other entry, so in a solid block the entries after this one
    /// still decode.
    Checksum,
    /// The same, said by a decoder that checks a whole unit of one entry
    /// itself and reads no further once it has: there is nothing after the
    /// entry to go on to.
    UnitChecksum,
    /// The decoder could not go on, or stopped at another length than the
    /// archive records. Nothing after that point in the same stream can be
    /// decoded.
    Decode,
}

impl Fault {
    /// Whether the unit's decoder can hand out the entries after this one.
    pub fn goes_on(self) -> bool {
        self == Self::Checksum
    }
}

/// What a failure to decode a unit's data proves: see
/// [`Format::damage_proof`] and [`read_fault`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Proof {
    /// Compressed data that ends before its decoder is done is damage too.
    /// Not where a decoder answers a failed allocation the same way, as the
    /// bzip2 crate does.
    pub end: bool,
}

/// A 7z entry in a block of several decoded to its end, to something other
/// than the CRC-32 the archive records for it. HatchZip takes this checksum
/// itself, so that the block's decoder is untouched by a mismatch: see
/// `sevenz::Checked`.
#[derive(Debug)]
pub struct WrongChecksum;

impl std::fmt::Display for WrongChecksum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("its data does not match its checksum (CRC mismatch)")
    }
}

impl std::error::Error for WrongChecksum {}

/// A decoder that takes a unit of one entry and checks it itself, as UnRAR
/// does a RAR file, found that entry's data damaged: it fails its checksum
/// or does not decode. What it handed out before that is what decoded, and
/// it reads no further. It prints as what the decoder said.
#[derive(Debug)]
pub struct UnitDamaged(pub String);

impl std::fmt::Display for UnitDamaged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnitDamaged {}

/// What the zip crate says when an entry it read to the end fails its CRC-32.
const ZIP_CHECKSUM: &str = "Invalid checksum";
/// What lzma-rust2 says about a match that reaches back before the data.
const LZMA_DISTANCE: &str = "dist overflow";

/// Whether `e`, a failed read of an entry's data in a unit with `proof`,
/// says the data is damaged, and how. Only what the decoders in this build
/// report for data they cannot decode counts. Anything else stops the run
/// as the error it is, with nothing cut: the system's own failures, which
/// carry its error number, and a decoder that could not get memory, which
/// lzma-rust2 reports from a read as [`io::ErrorKind::OutOfMemory`] since it
/// grows its dictionary while decoding.
///
/// - `InvalidData`: lzma-rust2, PPMd and sevenz-rust2 on data that does not
///   decode, the zip crate on a CRC-32 that does not match.
/// - `InvalidInput`: lzma-rust2 on an LZMA2 chunk header that is none,
///   flate2 on a deflate stream that does not decode, and the bzip2 crate
///   around its own error, of which only the two data errors count. flate2
///   reports every failure of inflate alike, but zlib-rs, the backend this
///   build is pinned to, takes all the memory it needs when the stream is
///   set up, so while reading it fails on the data alone.
/// - `UnexpectedEof`: compressed data that ends early, where
///   [`Proof::end`] says a decoder means nothing else by it.
pub fn read_fault(e: &io::Error, proof: Proof) -> Option<Fault> {
    use io::ErrorKind as Kind;
    if e.raw_os_error().is_some() {
        return None;
    }
    let inner = e.get_ref();
    if inner.is_some_and(|i| i.is::<WrongChecksum>()) {
        return Some(Fault::Checksum);
    }
    if inner.is_some_and(|i| i.is::<UnitDamaged>()) {
        return Some(Fault::UnitChecksum);
    }
    if let Some(bz) = inner.and_then(|i| i.downcast_ref::<bzip2::Error>()) {
        return matches!(bz, bzip2::Error::Data | bzip2::Error::DataMagic).then_some(Fault::Decode);
    }
    if let Some(sz) = inner.and_then(|i| i.downcast_ref::<sevenz_rust2::Error>()) {
        // What sevenz-rust2 says once a block of one file is out whole, the
        // only blocks whose check is left to it. Its reader fails every
        // read after that.
        return matches!(sz, sevenz_rust2::Error::ChecksumVerificationFailed)
            .then_some(Fault::UnitChecksum);
    }
    match e.kind() {
        Kind::InvalidData if e.to_string() == ZIP_CHECKSUM => Some(Fault::Checksum),
        Kind::InvalidData | Kind::InvalidInput => Some(Fault::Decode),
        Kind::UnexpectedEof if proof.end => Some(Fault::Decode),
        Kind::Other if e.to_string() == LZMA_DISTANCE => Some(Fault::Decode),
        _ => None,
    }
}

/// The archive is valid but uses something this build does not extract: an
/// unknown or unprovided check, an unknown filter, several xz streams, or a
/// dictionary too large to hold. Front ends report it as unsupported, never
/// as damage.
#[derive(Debug)]
pub struct Unsupported(pub anyhow::Error);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for Unsupported {}

/// The format name of RAR archives in the journal.
pub const RAR: &str = "rar";

/// The format name of native split ZIPs (`.z01`, ..., `.zip`) in the journal.
pub const SPLIT_ZIP: &str = zip::SPLIT;

/// Whether this build extracts RAR archives. Builds without UnRAR refuse
/// them before anything is touched.
pub const RAR_SUPPORTED: bool = cfg!(feature = "rar");

/// Whether UnRAR can read an archive handed over open, through its
/// descriptor. Only the Unix build can; elsewhere such a RAR is refused
/// before anything is touched.
pub const RAR_HELD: bool = platform::RAR_HELD;

/// Why a build without UnRAR refuses a RAR archive.
pub fn no_rar() -> anyhow::Error {
    anyhow::anyhow!(
        "this build of HatchZip does not include RAR support, and the archive was not \
         modified. Download the release build from hatchzip.dev or \
         github.com/xevrion/hatchzip/releases"
    )
}

/// How the password of an encrypted archive is proven before anything is
/// touched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordCheck {
    /// Decode the start of the smallest encrypted unit: a wrong password
    /// fails at once, or within the first blocks.
    Sample,
    /// The headers hold a check value for the password, so
    /// [`Format::prove_password`] answers without decoding anything.
    Headers,
    /// Only the checksum at the end of a file can tell, so the smallest
    /// encrypted unit is decoded whole, writing nothing.
    WholeUnit,
}

impl Unit {
    /// Saturates instead of wrapping: sizes come straight from the archive.
    pub fn size(&self) -> u64 {
        self.items
            .iter()
            .fold(0u64, |sum, i| sum.saturating_add(i.size))
    }
}

pub trait Format: Send + Sync {
    /// A worker decodes units on one thread. `threads` is a hint for codecs
    /// that can decode a single stream on several cores.
    fn worker(&self, threads: u32) -> Result<Box<dyn Worker + '_>>;

    /// For a unit holding one file whose data [`resumable`] can decode from
    /// the middle: where that data lies. Such units can free their archive
    /// bytes while they are extracted instead of only once they are done.
    fn stream(&self, _unit: &Unit) -> Result<Option<Stream>> {
        Ok(None)
    }

    /// For an archive that is one compressed stream, decodable only from the
    /// front: its single unit, extracted front to back while the bytes behind
    /// the decoder are freed.
    fn solid(&self) -> Option<&dyn SolidStream> {
        None
    }

    /// The stream `unit` is, if it is one: a unit of its own that decodes
    /// only from its front, whose bytes the engine frees while it is
    /// extracted, starting at the unit's start. For a compressed tar the
    /// one unit is the whole archive, which is what the default says.
    /// [`Format::solid`] stays "the whole archive is one stream": a format
    /// that overrides only this one has streamed units but is not a stream.
    fn solid_unit(&self, _unit: &Unit) -> Option<&dyn SolidStream> {
        self.solid()
    }

    /// The decoder finds a unit only by reading everything before it, and
    /// one handle can't be shared between threads. A batch is then decoded
    /// on one thread by one worker, lowest unit first, so the worker can
    /// walk forward instead of starting over for every unit.
    fn serial(&self) -> bool {
        false
    }

    /// Why the archive can't be extracted in place, if it can't: it can
    /// still be extracted while it is kept.
    fn refuses_in_place(&self) -> Option<String> {
        None
    }

    /// Most formats have a single reason to require keeping the archive.
    fn in_place_cause(&self, name: &'static str) -> crate::engine::InPlaceLimit {
        crate::engine::InPlaceLimit::Format(name)
    }

    /// Why the archive can't be extracted at all, kept or not, though it
    /// can still be listed.
    fn refuses_extraction(&self) -> Option<String> {
        None
    }

    /// What every byte of the archive is, for `cleanup`, which calls an
    /// archive extracted only when nothing in it is somewhere else: see
    /// [`accounted`]. `None` when the format can't say, or knows of data
    /// that is none of the entries in `units`. Only a freshly opened archive
    /// is asked, and no extraction asks.
    fn accounted(&self, _units: &[Unit]) -> Result<Option<accounted::Accounted>> {
        Ok(None)
    }

    /// What names the archive does not mark as UTF-8 were read as, if it
    /// has any. Only a ZIP can say nothing of its names' encoding.
    fn name_encoding(&self) -> Option<names::NameEncoding> {
        None
    }

    fn names_explicit(&self) -> bool {
        false
    }

    fn names_auto(&self) -> bool {
        false
    }

    /// For a unit that is a solid block: whether its compressed data has
    /// places decoding could restart at, for `check` to report. Read only,
    /// and nothing the extraction depends on: a block is still freed only
    /// once all of it is out. Finding them reads the block's packed data
    /// from its start, so the budget is what keeps this short.
    fn restarts(&self, _unit: &Unit, _budget: &mut lzma2::Budget) -> Option<BlockRestarts> {
        None
    }

    /// Whether a failure to decode `unit`'s data can mean the data is
    /// damaged and nothing else, and which failures ([`read_fault`]). A
    /// method this build may not fully support, or data that is decrypted on
    /// the way, fails the same way for other reasons, and another program
    /// could still read such an entry: it must never be taken for damage and
    /// cut from the archive.
    fn damage_proof(&self, _unit: &Unit) -> Option<Proof> {
        None
    }

    /// Why no run may save this archive's damaged entries and go on, where
    /// that is the format's to say. The engine refuses the cases every
    /// format shares, such as encrypted entries whose password is not
    /// proven for each of them by its headers.
    fn skip_refusal(&self) -> Option<&'static str> {
        None
    }

    fn password_check(&self) -> PasswordCheck {
        PasswordCheck::Sample
    }

    /// For [`PasswordCheck::Sample`]: whether decoding the start of `unit`
    /// with a wrong password fails, because the decrypted bytes go through
    /// a decompressor that refuses garbage. Data that is only decrypted
    /// decodes with any password until its checksum, so the engine reads
    /// its first file to the end instead.
    fn sample_proves(&self, _unit: &Unit) -> bool {
        true
    }

    /// Finds out which of the encodings a password may have is right, for
    /// the workers made afterwards, from `unit`, writing nothing. A unit of
    /// more than `limit` bytes is not decoded for that.
    fn settle_password(&self, _unit: &Unit, _limit: u64) {}

    /// Proves the password from the headers alone; only called when
    /// [`password_check`](Self::password_check) says it can.
    fn prove_password(&self) -> Result<()> {
        Ok(())
    }

    fn fixed_zip64(&self) -> bool {
        false
    }
}

/// What `check` reports about one solid block: see [`Format::restarts`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockRestarts {
    /// The bytes the block takes in the archive.
    pub packed: u64,
    /// The size of the files it holds.
    pub unpacked: u64,
    /// Its coders in the order 7-Zip lists them, such as `BCJ_X86 LZMA2`.
    pub method: String,
    pub restarts: Restarts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restarts {
    /// The block is one LZMA2 stream and its chunk headers were followed.
    Mapped {
        /// Chunks after the block's start that reset the dictionary, so a
        /// fresh decoder could start at them. Zero when the stream was
        /// written as one piece.
        points: u64,
        /// The most output between two neighbouring places decoding can
        /// start at, the block's start and end included.
        widest: u64,
        /// Whether `widest` is an upper bound, not a measure: a BCJ2 block's
        /// points are found in MAIN, and how much output lies between them
        /// takes decoding to know.
        estimated: bool,
    },
    /// The walk was ended before the block's end ([`lzma2::Budget::until`]),
    /// so only the block's beginning is known. No spacing is given: the
    /// widest gap may lie in the part that was not seen.
    Partial {
        /// Restart points among the chunks that were followed. The block
        /// has these and may have more.
        points: u64,
        /// How much of the block's output those chunks hold, counted from
        /// its start. Zero when the walk was ended before it read anything.
        output: u64,
    },
    Unmapped(Unmapped),
}

/// Why a block's restart points were not looked for, or could not be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unmapped {
    /// LZMA, the method before LZMA2, has no chunks: it restarts nowhere.
    Lzma,
    /// A filter sits in front of the LZMA2 data that a restart cannot
    /// carry: RISC-V, a BCJ filter given a start offset, or more than one.
    Filter,
    /// BCJ2 in a chain other than 7-Zip's: BCJ2 fed by LZMA2 (MAIN), two
    /// LZMA coders and a stored stream, which is searched as MAIN.
    Bcj2,
    Encrypted,
    /// Any other method, such as PPMd or Bzip2.
    OtherMethod,
    /// The chunk headers do not form the stream the block declares.
    Invalid,
    /// The archive could not be read where the block lies.
    Unreadable,
    /// More chunks or points than [`lzma2::Budget`] allows.
    TooLong,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Stored,
    /// Raw deflate, as ZIP stores it.
    Deflate,
}

#[derive(Clone, Debug)]
pub struct Stream {
    /// Where the file's data begins. The headers before it stay untouched
    /// until the unit is committed, so the archive still parses on resume.
    pub data_start: u64,
    /// Length of the data in the archive.
    pub packed: u64,
    pub codec: Codec,
    /// CRC-32 of the output, if the format records one.
    pub crc: Option<u32>,
}

pub trait Worker {
    /// Decodes `unit`, handing each item to `sink` in order.
    fn extract(&mut self, unit: &Unit, sink: &mut dyn Sink) -> Result<()>;

    /// Whether this worker decodes `unit` ahead of the entry it hands over,
    /// on other threads, so that a failure there shows up in whichever
    /// entry is being read when it is found, at no particular byte of it.
    fn decodes_ahead(&self, _unit: &Unit) -> bool {
        false
    }
}

pub trait Sink {
    fn item(&mut self, item: &Item, data: &mut dyn Read) -> Result<()>;
}

pub struct Opened {
    pub name: &'static str,
    pub format: Box<dyn Format>,
    pub units: Vec<Unit>,
    /// Everything from here to the end is saved before anything is reclaimed.
    pub tail_start: u64,
}

/// Parses the archive. `resume` carries the format recorded by an earlier
/// run, the tail it saved and its resume point, which a compressed tar is
/// read from; a fresh run sniffs the format instead. The password is only
/// needed for encrypted archives; whether it is right is found out when a
/// unit is decoded (see `Job::check_password`). `names` is how a ZIP's names
/// that are not UTF-8 are read, detected when `None`.
pub fn open(
    storage: &Arc<Storage>,
    resume: Option<(&str, Arc<Tail>, Option<&Resume>)>,
    password: Option<&str>,
    names: Option<names::NameEncoding>,
) -> Result<Opened> {
    open_with_names(
        storage,
        resume,
        password,
        names::NameMode::from_explicit(names),
        crate::renames::RenameRule::Default,
    )
}

/// [`open`] for what is left of an archive a run already read, with a ZIP's
/// names that are not UTF-8 read as `names`, what that run found them to be,
/// the way a resumed run or `restore` reads them. Detecting the encoding
/// again over fewer names can choose another one.
pub fn open_as_detected(
    storage: &Arc<Storage>,
    password: Option<&str>,
    names: Option<names::NameEncoding>,
) -> Result<Opened> {
    let names = names.unwrap_or(names::NameEncoding::Cp437);
    open_with_names(
        storage,
        None,
        password,
        names::NameMode::Detected(names),
        crate::renames::RenameRule::Default,
    )
}

pub(crate) use zip::Zip64Mode;

pub(crate) fn open_with_names(
    storage: &Arc<Storage>,
    resume: Option<(&str, Arc<Tail>, Option<&Resume>)>,
    password: Option<&str>,
    names: names::NameMode,
    rename_rule: crate::renames::RenameRule<'_>,
) -> Result<Opened> {
    let fixed = false;
    let mode = if resume.is_some() {
        Zip64Mode::from_journal(fixed)
    } else {
        Zip64Mode::Probe
    };
    open_with_names_mode(mode, storage, resume, password, names, rename_rule)
}

pub(crate) fn open_with_names_and_zip64(
    fixed_zip64: bool,
    storage: &Arc<Storage>,
    resume: Option<(&str, Arc<Tail>, Option<&Resume>)>,
    password: Option<&str>,
    names: names::NameMode,
    rename_rule: crate::renames::RenameRule<'_>,
) -> Result<Opened> {
    open_with_names_mode(
        Zip64Mode::from_journal(fixed_zip64),
        storage,
        resume,
        password,
        names,
        rename_rule,
    )
}

fn open_with_names_mode(
    zip64_mode: Zip64Mode,
    storage: &Arc<Storage>,
    resume: Option<(&str, Arc<Tail>, Option<&Resume>)>,
    password: Option<&str>,
    names: names::NameMode,
    rename_rule: crate::renames::RenameRule<'_>,
) -> Result<Opened> {
    let fresh = resume.is_none();
    let (name, tail, point) = match resume {
        Some((name, tail, point)) => (name.to_string(), Some(tail), point),
        None => (sniff(storage)?.to_string(), None, None),
    };
    if storage.selected_volumes() && parts_in_one_folder_only(&name) {
        return Err(parts_in_one_folder(storage.primary(), &name));
    }
    // UnRAR opens an archive handed over open through its descriptors
    // (vendor/unrar-ng-sys/HATCHZIP.md), which only the Unix build takes.
    if name == RAR && storage.is_held() && !platform::RAR_HELD {
        bail!(
            "{} is a RAR archive, which HatchZip can only open by its path here. Nothing was \
             modified",
            storage.primary().display()
        );
    }
    match name.as_str() {
        "zip" => zip::open(storage, tail, password, names, rename_rule),
        zip::SPLIT => zip::open_split(storage, tail, password, names, rename_rule, zip64_mode),
        "7z" => sevenz::open(storage, tail, password, point),
        "tar" => tar::open(storage, tail),
        ar::NAME => ar::open(storage, tail),
        iso::NAME => iso::open(storage, tail),
        #[cfg(feature = "dmg")]
        disk_image::NAME => disk_image::open(storage),
        rpm::NAME => rpm::open(storage, tail),
        #[cfg(feature = "rar")]
        RAR => rar::open(storage, tail.is_some(), password, point),
        #[cfg(not(feature = "rar"))]
        RAR => Err(no_rar()),
        targz::NAME => targz::open(storage, point),
        targz::RAW => targz::open_raw(storage, point),
        tarbz2::RAW => tarbz2::open_raw(storage, point),
        tarbz2::NAME => tarbz2::open(storage, point),
        tarxz::NAME => tarxz::open(storage, point)
            .map_err(|e| maybe_one_file(e, storage, fresh, &[".tar.xz", ".txz"])),
        tarzst::NAME => tarzst::open(storage, point)
            .map_err(|e| maybe_one_file(e, storage, fresh, &[".tar.zst", ".tzst"])),
        tarxz::RAW => tarxz::open_raw(storage, point),
        tarzst::RAW => tarzst::open_raw(storage, point),
        other => bail!("unknown archive format '{other}' in the journal"),
    }
}

/// An `.xz` or `.zst` whose start could not be decoded opens as a tar, to
/// say what is wrong with it, though nothing showed it is one. Unless its
/// name says so, the advice must work for one file, as it also does for a
/// tar: the tool's output to a file.
fn maybe_one_file(
    e: anyhow::Error,
    storage: &Storage,
    fresh: bool,
    tar_names: &[&str],
) -> anyhow::Error {
    let name = storage.primary().file_name().unwrap_or_default();
    if fresh && !named_with(&name.to_string_lossy(), tar_names) {
        raw::for_one_file(e)
    } else {
        e
    }
}

/// What turns the first `keep` bytes of a half-extracted archive back into an
/// archive any tool opens.
pub struct NewIndex {
    /// Written at `keep`.
    pub append: Vec<u8>,
    /// Written over bytes below `keep`: the 7z start header, which has to
    /// point at the new header.
    pub patches: Vec<(u64, Vec<u8>)>,
    /// `append` is a new last volume of its own, created at the last
    /// recorded part's path, which the extraction deleted, instead of being
    /// written at `keep`: a native split ZIP whose `.zip` is gone.
    pub new_last: bool,
}

/// Lists the entries of a [`SolidStream`]'s walk from `from` once to the
/// end, and measures how the output runs ahead of the decoded bytes, which
/// the space check needs. Damage found here, in the pass that runs before
/// anything is touched and again from the resume point of a resumed run,
/// stops the run.
///
/// A pass from the start of a single-file archive is remembered in the
/// storage's [`storage::Reads`] when a front end asked for that with
/// [`storage::Reads::remember_scans`]. A later open of the same file with the same
/// `Reads` reuses it instead of decoding the stream again, but only when the
/// file is exactly as it was when the pass began (see [`Scanned`]).
fn scan(
    storage: &Storage,
    solid: &dyn SolidStream,
    from: Option<&Resume>,
) -> Result<(Vec<Item>, Profile)> {
    let identity = storage.identity().filter(|_| from.is_none());
    if let Some(now) = identity
        && let Some(known) = storage.reads().scanned()
        && known.identity == now
    {
        return Ok((known.items.clone(), known.profile.clone()));
    }
    let (items, profile) = walk_scan(solid, from, storage.reads().budget())?;
    if let Some(identity) = identity
        && storage.reads().remembers()
    {
        storage.reads().keep_scan(Some(Arc::new(Scanned {
            identity,
            items: items.clone(),
            profile: profile.clone(),
        })));
    }
    Ok((items, profile))
}

/// The listing and measure of one whole pass over a compressed tar, with the
/// file's identity (size, times, inode, volume) from before the pass began.
/// Only an open that finds the file with that exact identity may use it, so
/// anything that changed the file since, or replaced it, makes the next open
/// decode the stream itself. What the extraction later checks while it writes
/// (checksums, sizes) is not part of this and is never skipped.
#[derive(Debug)]
pub struct Scanned {
    identity: platform::Identity,
    items: Vec<Item>,
    profile: Profile,
}

fn walk_scan(
    solid: &dyn SolidStream,
    from: Option<&Resume>,
    budget: Option<storage::Budget>,
) -> Result<(Vec<Item>, Profile)> {
    let from_byte = from.map_or(0, |r| r.bit / 8);
    let mut decoded = 0u64;
    let mut w = solid.walk(from)?;
    if let Some(budget) = budget {
        w.limit(budget);
    }
    let mut items = Vec::new();
    let mut p = Profile::default();
    let (mut out, mut last) = (0u64, 0u64);
    // The open file's bytes so far, an earlier run's included. A tar walker
    // ends a file at exactly its size; a raw file still being counted ends
    // where the stream does, which is how its listed size is set.
    let mut seen = 0u64;
    loop {
        match w.next(usize::MAX)? {
            Event::Entry { item, done, .. } => {
                seen = done;
                items.push(item);
                if let Some(budget) = budget {
                    budget.check(items.len(), decoded)?;
                }
            }
            Event::Data(d) => {
                decoded = decoded.saturating_add(d.len() as u64);
                if let Some(budget) = budget {
                    budget.check(items.len(), decoded)?;
                }
                out = out.saturating_add(d.len() as u64);
                seen = seen.saturating_add(d.len() as u64);
            }
            Event::FileEnd => {
                if let Some(file) = items.last_mut() {
                    file.size = seen;
                }
                let pad = seen.checked_next_multiple_of(4096).unwrap_or(u64::MAX) - seen;
                out = out.saturating_add(pad);
            }
            Event::Point => {
                let consumed = w
                    .point_byte()
                    .unwrap_or(from_byte)
                    .saturating_sub(from_byte);
                p.lead = p.lead.max(out as i128 - consumed as i128);
                p.gap = p.gap.max(out.saturating_sub(last));
                last = out;
            }
            Event::End => break,
        }
    }
    p.gap = p.gap.max(out.saturating_sub(last));
    p.files = out;
    p.notes = w.notes();
    size_links(&mut items);
    p.links = items
        .iter()
        .filter(|i| i.kind != Kind::File)
        .fold(0u64, |sum, i| {
            let size = i.size.checked_next_multiple_of(4096).unwrap_or(u64::MAX);
            sum.saturating_add(size)
        });
    Ok((items, p))
}

/// Builds the [`NewIndex`] for the entries that start below `keep`, from
/// the tail an earlier run saved. `hard_links` are tar links already cut off
/// whose targets are still in the archive. `password` is only used for a
/// RAR with encrypted file names, whose end header is encrypted too.
pub fn rebuild_index(
    format: &str,
    storage: &Storage,
    tail: Arc<Tail>,
    keep: u64,
    hard_links: &[(&Path, &Path)],
    password: Option<&str>,
    fixed_zip64: bool,
) -> Result<NewIndex> {
    let zip64_mode = Zip64Mode::from_journal(fixed_zip64);
    if format == zip::SPLIT {
        let (append, new_last) =
            zip::rebuild_split_index_with(storage.parts(), &tail, keep, zip64_mode)?;
        return Ok(NewIndex {
            append,
            patches: Vec::new(),
            new_last,
        });
    }
    let (append, patches) = match format {
        "zip" => (
            zip::rebuild_index_with(&tail, keep, zip64_mode)?,
            Vec::new(),
        ),
        "tar" => (tar::closing(hard_links)?, Vec::new()),
        ar::NAME => (Vec::new(), Vec::new()),
        iso::NAME => iso::rebuild(storage, keep)?,
        rpm::NAME => (Vec::new(), Vec::new()),
        #[cfg(feature = "dmg")]
        disk_image::NAME => (Vec::new(), Vec::new()),
        "7z" => {
            let (header, start) = sevenz::rebuild_header(storage, tail, keep)?;
            (header, vec![(0, start)])
        }
        // No index: the last volume left only needs its end header back, and
        // its main header not to point at records that are gone.
        #[cfg(feature = "rar")]
        RAR => rar::closing(storage, keep, password)?,
        #[cfg(not(feature = "rar"))]
        RAR => {
            let _ = password;
            return Err(no_rar());
        }
        other => bail!("unknown archive format '{other}' in the journal"),
    };
    Ok(NewIndex {
        append,
        patches,
        new_last: false,
    })
}

fn sniff(storage: &Arc<Storage>) -> Result<&'static str> {
    let name = storage
        .primary()
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    // Nothing in any format is an empty file. Without this a 0-byte `.tar`
    // "extracts" its no entries and removes the file, which hides a failed
    // download behind a success.
    if storage.original_len() == 0 {
        return Err(Damaged(anyhow::anyhow!(
            "{name} is empty (0 bytes), so there is nothing to extract; download it again. \
             Nothing was modified"
        ))
        .into());
    }
    // Named `.z01` and opened with its `.zip`: the first segment of a native
    // split ZIP. Its index is in the last segment, in a form only `zip`'s
    // split reader takes.
    if storage.parts().len() > 1 && storage::is_split_zip(storage.primary()) {
        return Ok(zip::SPLIT);
    }
    let mut head = [0u8; 512];
    let mut r = storage.reader(None);
    let n = read_up_to(&mut r, &mut head)?;
    let head = &head[..n];
    #[cfg(feature = "dmg")]
    if disk_image::matches_head(storage, head)? {
        return Ok(disk_image::NAME);
    }
    let starts = |magic: &[u8]| head.starts_with(magic);
    if starts(b"7z\xBC\xAF\x27\x1C") {
        return Ok("7z");
    }
    let is_tar = |head: &[u8]| head.len() >= 263 && &head[257..262] == b"ustar";
    if is_tar(head) {
        return Ok("tar");
    }
    if starts(ar::MAGIC) {
        return Ok(ar::NAME);
    }
    if rpm::is_rpm(head) {
        return Ok(rpm::NAME);
    }
    if starts(b"\x1F\x8B") {
        if named_with(&name, &[".tar.gz", ".tgz", ".taz"]) {
            return Ok(targz::NAME);
        }
        let head = surfaced(targz::head(storage, HEAD), &name)?;
        return Ok(if looks_like_tar(&head) {
            targz::NAME
        } else {
            targz::RAW
        });
    }
    if starts(b"\xFD7zXZ\x00") {
        if named_with(&name, &[".tar.xz", ".txz"]) || compressed_tar(tarxz::head(storage, HEAD)) {
            return Ok(tarxz::NAME);
        }
        return Ok(tarxz::RAW);
    }
    if starts(b"BZh") {
        if named_with(&name, &[".tar.bz2", ".tbz2", ".tbz"]) {
            return Ok(tarbz2::NAME);
        }
        let head = surfaced(tarbz2::head(storage, HEAD), &name)?;
        return Ok(if looks_like_tar(&head) {
            tarbz2::NAME
        } else {
            tarbz2::RAW
        });
    }
    let zstd_magic = head.len() >= 4 && {
        let magic = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        magic == 0xFD2F_B528 || (magic & 0xFFFF_FFF0) == 0x184D_2A50
    };
    if zstd_magic {
        // Look inside, as for gzip: a plain .zst of one file is not an
        // archive. pzstd puts a skippable frame first, so the magic alone
        // does not say where the first real frame is.
        if named_with(&name, &[".tar.zst", ".tzst"]) || compressed_tar(tarzst::head(storage, HEAD))
        {
            return Ok(tarzst::NAME);
        }
        return Ok(tarzst::RAW);
    }
    if starts(b"Rar!\x1A\x07") {
        return Ok(RAR);
    }
    if starts(b"PK\x03\x04") || starts(b"PK\x05\x06") {
        return Ok("zip");
    }
    if !ends_as_a_zip(storage) && iso::is_iso(&mut |o, b| read_at_offset(storage, o, b))? {
        return Ok(iso::NAME);
    }
    // Before the name: a .tar.lz4 is LZ4 whatever its name says.
    if let Some(why) = not_supported_yet(storage, head, &name)? {
        return Err(Unsupported(why).into());
    }
    #[cfg(feature = "dmg")]
    if disk_image::matches_tail(storage, head)? {
        return Ok(disk_image::NAME);
    }
    if let Some(what) = misnamed(storage, head, &name) {
        return Err(Damaged(anyhow::anyhow!(
            "{name} does not start like {what} archive, so it is damaged or not what its \
             name says; download it again. Nothing was modified"
        ))
        .into());
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".tar") || lower.contains(".tar.") {
        return Ok("tar");
    }
    // Anything else gets a ZIP parse: self-extracting archives put an
    // executable in front, so the signature isn't at the start.
    Ok("zip")
}

/// A gzip or bzip2 head that could not be read, as the error the run stops
/// with: damage in the stream, or a volume that can't be read, which is
/// not damage. Its name does not say it is a tar, so the advice is for one
/// file, which also gets a tar's bytes back.
fn surfaced(head: Result<Vec<u8>>, name: &str) -> Result<Vec<u8>> {
    head.map_err(|e| {
        if e.downcast_ref::<std::io::Error>().is_some() {
            e
        } else {
            anyhow::Error::new(Damaged(e))
        }
    })
    .with_context(|| {
        format!("checking {name} (nothing was changed); if it is damaged, download it again")
    })
    .map_err(raw::for_one_file)
}

/// How much of a compressed stream [`compressed_tar`] looks at: the first
/// tar header block.
const HEAD: usize = 512;

/// Whether an xz or zstd stream whose name does not say holds a tar, from
/// the first [`HEAD`] bytes it decodes to: one file otherwise, a disk
/// image or a dump. Only what a tar header looks like decides, never
/// whether the tar parser takes it: a tar whose first entry the parser
/// refuses (a sparse file, an oversized header) must be refused as a tar,
/// not extracted as one file and deleted. A stream of zeros is one file
/// under a bare name, even one as short as an empty tar: taken as a tar it
/// would extract nothing and the file and its length would be gone. A tar
/// name still opens an empty tar as one. A stream that can't be read this
/// far goes the tar way, as every xz and zstd stream did before, and its
/// open says what is wrong.
fn compressed_tar(head: Result<Vec<u8>>) -> bool {
    head.map_or(true, |head| looks_like_tar(&head))
}

/// [`compressed_tar`]'s answer for a head that was read whole.
fn looks_like_tar(head: &[u8]) -> bool {
    let ustar = head.len() >= 263 && &head[257..262] == b"ustar";
    ustar || tar_header_adds_up(head)
}

/// The format `name` promises when the signatures already looked for are not
/// there, so the file would otherwise fall through to a ZIP parse that
/// refuses it with "Could not find EOCD". A ZIP whose index is found still
/// opens whatever it is named, as a self-extracting archive does, and a tar
/// header that adds up still opens as a tar.
fn misnamed(storage: &Storage, head: &[u8], name: &str) -> Option<&'static str> {
    const NAMES: &[(&[&str], &str)] = &[
        (&[".7z"], "a 7z"),
        (&[".rar"], "a RAR"),
        (&[".tar.gz", ".tgz", ".taz"], "a gzip-compressed tar"),
        (&[".tar.bz2", ".tbz2", ".tbz"], "a bzip2-compressed tar"),
        (&[".tar.xz", ".txz"], "an xz-compressed tar"),
        (&[".tar.zst", ".tzst"], "a zstd-compressed tar"),
    ];
    let what = NAMES.iter().find(|(exts, _)| named_with(name, exts))?.1;
    if tar_header_adds_up(head) || zip_has_an_index(storage.primary()) {
        return None;
    }
    Some(what)
}

/// Whether `head` starts with a tar header block whose checksum adds up,
/// which an old tar without the `ustar` mark still has.
fn tar_header_adds_up(head: &[u8]) -> bool {
    let Some(block) = head.get(..512) else {
        return false;
    };
    let Ok(stored) = ::tar::Header::from_byte_slice(block).cksum() else {
        return false;
    };
    // The checksum counts its own 8 bytes as spaces.
    let sum: u32 = block
        .iter()
        .enumerate()
        .map(|(i, b)| u32::from(if (148..156).contains(&i) { b' ' } else { *b }))
        .sum();
    sum == stored
}

/// Why a file in a format people bring but HatchZip doesn't extract yet is
/// refused, found by its signature. Without this, the ZIP parse that every
/// unknown file falls through to refuses it with "Could not find EOCD",
/// which reads like a damaged download.
///
/// A file that also ends as a ZIP, such as an ISO with a ZIP
/// appended, is left to the ZIP parse as before. Short magics also check a
/// byte of structure after them, so a stray `1F 9D` or `60 EA` at the start
/// of some other file still gets the ZIP message.
fn not_supported_yet(storage: &Storage, head: &[u8], name: &str) -> Result<Option<anyhow::Error>> {
    let Some((is, tool)) = unsupported_by_head(head) else {
        return Ok(None);
    };
    if ends_as_a_zip(storage) {
        return Ok(None);
    }
    Ok(Some(anyhow::anyhow!(
        "{name} {is}, which HatchZip doesn't extract yet. {tool}; see \
         github.com/xevrion/hatchzip/blob/main/docs/formats.md. Nothing was modified"
    )))
}

fn unsupported_by_head(head: &[u8]) -> Option<(&'static str, &'static str)> {
    if head.starts_with(b"\x04\x22\x4D\x18") {
        return Some((
            "is LZ4-compressed (.lz4)",
            "Decompress it with lz4 -d first; if it holds a tar, HatchZip can extract that",
        ));
    }
    if head.starts_with(b"MSCF\0\0\0\0") {
        return Some(("is a cabinet file (.cab)", "7-Zip can extract it"));
    }
    let starts = |magic: &[u8]| head.starts_with(magic);
    let all = |range: std::ops::Range<usize>, ok: fn(&u8) -> bool| {
        head.get(range).is_some_and(|b| b.iter().all(ok))
    };
    let octal = |b: &u8| (b'0'..=b'7').contains(b);
    if starts(b"MSWIM\0\0\0") {
        return Some((
            "is a Windows image (.wim)",
            "7-Zip or wimlib can extract it",
        ));
    }
    // Version 1 follows the magic and the header size.
    if starts(b"xar!") && head.get(6..8) == Some(&[0, 1]) {
        return Some((
            "is a xar archive (.xar or .pkg)",
            "xar -x extracts it, and on macOS pkgutil --expand opens a .pkg",
        ));
    }
    // The ASCII cpio headers are all digits up to the name.
    let cpio = (starts(b"070701") || starts(b"070702")) && all(6..110, u8::is_ascii_hexdigit)
        || starts(b"070707") && all(6..76, octal)
        || is_binary_cpio(head);
    if cpio {
        return Some((
            "is a cpio archive (.cpio)",
            "cpio -id or bsdtar -xf extracts it",
        ));
    }
    // compress(1): the third byte holds the code size, 9 to 16 bits, and two
    // bits that are always zero.
    if starts(b"\x1F\x9D")
        && head
            .get(2)
            .is_some_and(|b| b & 0x60 == 0 && (9..=16).contains(&(b & 0x1F)))
    {
        return Some((
            "is compress-compressed (.Z)",
            "Decompress it with uncompress or gzip -d first; if it holds a tar, HatchZip can \
             extract that",
        ));
    }
    // LHA: the method, -lh0- to -lh7- or -lhd-, after the header size and
    // checksum.
    if head.get(2..5) == Some(b"-lh")
        && head.get(5).is_some_and(|b| b"01234567d".contains(b))
        && head.get(6) == Some(&b'-')
    {
        return Some((
            "is an LHA archive (.lzh or .lha)",
            "lha x or 7-Zip can extract it",
        ));
    }
    // ARJ: the main header comes first, with file type 2 and a basic header
    // of at most 2600 bytes.
    if starts(b"\x60\xEA") && head.len() > 10 {
        let size = u16::from_le_bytes([head[2], head[3]]);
        if (1..=2600).contains(&size) && head[10] == 2 {
            return Some(("is an ARJ archive (.arj)", "7-Zip or arj x can extract it"));
        }
    }
    None
}

/// Whether `head` starts with an old binary cpio header, in either byte
/// order: 26 bytes of fields, then a name whose size they give, ending in
/// a zero byte.
fn is_binary_cpio(head: &[u8]) -> bool {
    let u16_at = |at: usize, le: bool| {
        let b = [head[at], head[at + 1]];
        if le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        }
    };
    if head.len() < 28 {
        return false;
    }
    let le = match head[..2] {
        [0xC7, 0x71] => true,
        [0x71, 0xC7] => false,
        _ => return false,
    };
    let mode = u16_at(6, le);
    let name = u16_at(20, le) as usize;
    mode & 0o170000 != 0 && name >= 1 && head.get(26 + name - 1) == Some(&0)
}

/// Reads `buf.len()` bytes at `offset`; false when the file is shorter.
fn read_at_offset(storage: &Storage, offset: u64, buf: &mut [u8]) -> Result<bool> {
    if storage.original_len() < offset + buf.len() as u64 {
        return Ok(false);
    }
    let mut r = storage.reader(None);
    r.seek(SeekFrom::Start(offset))?;
    Ok(read_up_to(&mut r, buf)? == buf.len())
}

/// Whether the file ends with a ZIP end record whose comment runs exactly
/// to the end, as a file made to be read as a ZIP does. A ZIP stored inside
/// a disk image, with anything after it, doesn't count.
fn ends_as_a_zip(storage: &Storage) -> bool {
    const MAX: u64 = 22 + 0xFFFF;
    let len = storage.original_len();
    if len < 22 {
        return false;
    }
    let start = len.saturating_sub(MAX);
    let mut r = storage.reader(None);
    if r.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut tail = Vec::with_capacity((len - start) as usize);
    if r.take(len - start).read_to_end(&mut tail).is_err() {
        return false;
    }
    (0..=tail.len() - 22).any(|p| {
        tail[p..p + 4] == *b"PK\x05\x06"
            && p + 22 + u16::from_le_bytes([tail[p + 20], tail[p + 21]]) as usize == tail.len()
    })
}

/// The file's own name ends with one of `exts`, alone or before a numeric
/// split suffix such as `.001`. The folders it sits in don't count.
fn named_with(name: &str, exts: &[&str]) -> bool {
    let name = name.to_ascii_lowercase();
    let base = match name.rsplit_once('.') {
        Some((base, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => &name,
    };
    exts.iter().any(|e| base.ends_with(e))
}

/// Whether a ZIP's end record sits in its last 64 KiB, which every archive
/// this crate can open has.
fn zip_has_an_index(path: &Path) -> bool {
    const MAX: u64 = 22 + 0xFFFF;
    let Ok(storage) = Storage::open(path, false) else {
        return false;
    };
    let len = storage.original_len();
    if len < 22 {
        return false;
    }
    let start = len.saturating_sub(MAX);
    let mut r = storage.reader(None);
    if r.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut tail = Vec::with_capacity((len - start) as usize);
    if r.take(len - start).read_to_end(&mut tail).is_err() {
        return false;
    }
    let has = |magic: &[u8]| tail.windows(magic.len()).any(|w| w == magic);
    has(b"PK\x05\x06") || has(b"PK\x06\x06")
}

/// The format `path` holds, from its signature, or `None` when it is not a
/// file this build can extract. Links and folders are not considered.
pub fn detect(path: &Path) -> Option<&'static str> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut head = [0u8; 512];
    let n = read_up_to(&mut fs::File::open(path).ok()?, &mut head).ok()?;
    let head = &head[..n];
    let storage = Storage::open(path, false).ok()?;
    #[cfg(feature = "dmg")]
    if disk_image::matches_head(&storage, head).ok()? {
        return Some(disk_image::NAME);
    }
    let starts = |magic: &[u8]| head.starts_with(magic);
    if starts(b"7z\xBC\xAF\x27\x1C") {
        return Some("7z");
    }
    if head.len() >= 263 && &head[257..262] == b"ustar" {
        return Some("tar");
    }
    if starts(ar::MAGIC) {
        return Some(ar::NAME);
    }
    if rpm::is_rpm(head) {
        return Some(rpm::NAME);
    }
    if !ends_as_a_zip(&storage)
        && iso::is_iso(&mut |o, b| read_at_offset(&storage, o, b)).unwrap_or(false)
    {
        return Some(iso::NAME);
    }
    // The same decision `sniff` makes, except that a stream that can't be
    // read is no archive to offer.
    if starts(b"\xFD7zXZ\x00") {
        let storage = Arc::new(Storage::open(path, false).ok()?);
        let head = tarxz::head(&storage, HEAD).ok()?;
        return Some(if looks_like_tar(&head) {
            tarxz::NAME
        } else {
            tarxz::RAW
        });
    }
    if starts(b"Rar!\x1A\x07") {
        return cfg!(feature = "rar").then_some(RAR);
    }
    if starts(b"\x1F\x8B") {
        let storage = Storage::open(path, false).ok()?;
        let head = targz::head(&storage, HEAD).ok()?;
        return Some(if looks_like_tar(&head) {
            targz::NAME
        } else {
            targz::RAW
        });
    }
    if starts(b"BZh") {
        let storage = Storage::open(path, false).ok()?;
        let head = tarbz2::head(&storage, HEAD).ok()?;
        return Some(if looks_like_tar(&head) {
            tarbz2::NAME
        } else {
            tarbz2::RAW
        });
    }
    let zstd = head.len() >= 4 && {
        let magic = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        magic == 0xFD2F_B528 || (magic & 0xFFFF_FFF0) == 0x184D_2A50
    };
    if zstd {
        let storage = Arc::new(Storage::open(path, false).ok()?);
        let head = tarzst::head(&storage, HEAD).ok()?;
        return Some(if looks_like_tar(&head) {
            tarzst::NAME
        } else {
            tarzst::RAW
        });
    }
    if starts(b"PK\x03\x04") || starts(b"PK\x05\x06") {
        return zip_has_an_index(path).then_some("zip");
    }
    #[cfg(feature = "dmg")]
    if unsupported_by_head(head).is_none() && disk_image::matches_tail(&storage, head).ok()? {
        return Some(disk_image::NAME);
    }
    None
}

/// Whether an archive in `format` extracts to one file and nothing else: a
/// compressed file that is not a tar, such as `game.img.xz`.
pub fn extracts_one_file(format: &str) -> bool {
    [tarxz::RAW, tarzst::RAW, targz::RAW, tarbz2::RAW].contains(&format)
}

/// Whether the parts of an archive in `format` can only be extracted from
/// one folder: a tar, plain or compressed. See [`parts_in_one_folder`].
pub fn parts_in_one_folder_only(format: &str) -> bool {
    [
        "tar",
        ar::NAME,
        iso::NAME,
        targz::NAME,
        tarbz2::NAME,
        tarxz::NAME,
        tarzst::NAME,
        tarxz::RAW,
        tarzst::RAW,
        targz::RAW,
        tarbz2::RAW,
    ]
    .contains(&format)
}

/// Why the parts of the tar in `format` whose first part is `primary` can't
/// be picked from several folders, refused before anything is touched.
///
/// A set picked so commits whole units, and its journal never holds a
/// resume point inside one, which the one stream of a compressed tar
/// records as it goes. A plain tar has no checksum of its data, so a part
/// of another archive with the name and size of one of its own would be
/// extracted as its own, and cut and deleted with the rest; parts found
/// next to each other at least came together.
pub fn parts_in_one_folder(primary: &Path, format: &str) -> anyhow::Error {
    if format == "tar" {
        return anyhow::anyhow!(
            "{} is a tar archive, which has no checksums to tell its own parts from those of \
             another archive, so its parts can only be extracted from one folder. Put every \
             part next to the first one and try again. Nothing was modified",
            primary.display()
        );
    }
    let what = if [tarxz::RAW, tarzst::RAW, targz::RAW, tarbz2::RAW].contains(&format) {
        "compressed file"
    } else {
        "compressed tar"
    };
    anyhow::anyhow!(
        "{} is a {what}, whose parts can only be extracted from one folder. Put every part \
         next to the first one and try again. Nothing was modified",
        primary.display()
    )
}

/// The format `path` holds if its name claims an archive format and its
/// signature agrees. Both matter: `.jar`, `.docx`, `.pk3` and `.apk` are
/// ZIPs, and `.ova` and `.gem` are tars, and none of them should be offered.
/// Nor is a bare `.xz`, `.zst`, `.gz` or `.bz2`, which `extract` opens as
/// one file: those are mostly logs, man pages and web assets, and gzip may
/// not write one again byte for byte once an in-place run removed it.
///
/// A `.z01` that starts like the first segment of a native split ZIP is
/// [`SPLIT_ZIP`]. That says nothing about the rest of the set, which
/// [`crate::session::nested_offer`] checks before offering it.
pub fn nested_kind(path: &Path) -> Option<&'static str> {
    if storage::is_split_zip(path) {
        return starts_like_split_zip(path).then_some(SPLIT_ZIP);
    }
    let expected = named_format(path)?;
    (detect(path)? == expected).then_some(expected)
}

/// The archive format the name of `path` claims, the first part of a
/// numbered set (`game.7z.001`) included, without reading the file.
pub fn named_format(path: &Path) -> Option<&'static str> {
    let base = match storage::split_suffix(path) {
        Some((base, _, 1)) => std::borrow::Cow::Owned(base),
        Some(_) => return None,
        None => std::borrow::Cow::Borrowed(path),
    };
    let name = base.file_name()?.to_string_lossy().to_ascii_lowercase();
    let expected = if name.ends_with(".zip") {
        "zip"
    } else if name.ends_with(".7z") {
        "7z"
    } else if name.ends_with(".tar") {
        "tar"
    } else if [".tar.gz", ".tgz", ".taz"]
        .iter()
        .any(|e| name.ends_with(e))
    {
        targz::NAME
    } else if [".tar.xz", ".txz"].iter().any(|e| name.ends_with(e)) {
        tarxz::NAME
    } else if [".tar.zst", ".tzst"].iter().any(|e| name.ends_with(e)) {
        tarzst::NAME
    } else if [".tar.bz2", ".tbz2", ".tbz"]
        .iter()
        .any(|e| name.ends_with(e))
    {
        tarbz2::NAME
    } else if name.ends_with(".rar") {
        RAR
    } else if name.ends_with(".deb") {
        ar::NAME
    } else if name.ends_with(".iso") {
        iso::NAME
    } else if cfg!(feature = "dmg") && name.ends_with(".dmg") {
        "dmg"
    } else if name.ends_with(".rpm") {
        rpm::NAME
    } else {
        return None;
    };
    Some(expected)
}

/// Whether the file at `path` starts the way the split reader takes a first
/// segment: the split marker `zip -s` writes, or the marker of a split that
/// needed one segment, then a local header; or a local header straight
/// away. `detect` never names such a file, as the marker is no signature.
fn starts_like_split_zip(path: &Path) -> bool {
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let mut head = [0u8; 8];
    let Ok(n) = fs::File::open(path).and_then(|mut f| read_up_to(&mut f, &mut head)) else {
        return false;
    };
    let head = &head[..n];
    let local: &[u8] = b"PK\x03\x04";
    head.starts_with(local)
        || ((head.starts_with(b"PK\x07\x08") || head.starts_with(b"PK00")) && &head[4..] == local)
}

fn read_up_to(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

/// Gives every hard link the size of the file it points to. Links are
/// copied where the filesystem can't hard link, so the space check counts
/// them at that size, and the file may come after the link in the archive,
/// so this waits for the whole listing. Shared by tar, compressed tar and
/// [`crate::listing`], so all three count links alike.
pub(crate) fn size_links<'a>(items: impl IntoIterator<Item = &'a mut Item>) {
    let mut items: Vec<&mut Item> = items.into_iter().collect();
    let files: std::collections::HashMap<PathBuf, u64> = items
        .iter()
        .filter(|i| i.kind == Kind::File)
        .map(|i| (i.path.clone(), i.size))
        .collect();
    for item in &mut items {
        if let Kind::HardLink(target) = &item.kind {
            item.size = files.get(target).copied().unwrap_or(0);
        }
    }
}

/// Turns an archive member name into a relative path that can't leave the
/// output folder. Leading slashes are dropped, as tar does; `..`, NUL bytes
/// and drive letters are refused. A `\` separates folders like `/`, since
/// ZIP and 7z archives made on Windows can hold either; where only `/` does,
/// see [`safe_unix_path`].
pub fn safe_path(name: &str) -> Option<PathBuf> {
    path_of(name.split(['/', '\\']))
}

/// [`safe_path`] for the formats that name files as Unix does, with `/`
/// between folders and `\` a character like any other: tar, ar, cpio and
/// disc images. systemd's unit files have one, as in
/// `dev-disk-by\x2duuid.swap`. On Windows, where no name can hold a `\`, it
/// still separates folders. What [`safe_path`] refuses is refused here too:
/// `..\x` is a plain name on Unix, but no tool there writes it by accident.
pub fn safe_unix_path(name: &str) -> Option<PathBuf> {
    safe_path(name)?;
    path_of(name.split(std::path::is_separator))
}

fn path_of<'a>(parts: impl Iterator<Item = &'a str>) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in parts {
        match part {
            p if p.contains('\0') => return None,
            "" | "." => {}
            ".." => return None,
            // A leading `C:` names a drive. Any other `:` is left to
            // `platform::name_problem`, as it is a normal name character
            // outside Windows, like in `10:30.txt`.
            p if out.as_os_str().is_empty()
                && p.len() == 2
                && p.as_bytes()[0].is_ascii_alphabetic()
                && p.ends_with(':') =>
            {
                return None;
            }
            p => out.push(p),
        }
    }
    let clean = out.components().all(|c| matches!(c, Component::Normal(_)));
    (clean && !out.as_os_str().is_empty()).then_some(out)
}

/// Unix permission bits as 7-Zip and Info-ZIP store them in the high half of
/// the Windows attributes.
fn unix_mode_from_attributes(attrs: u32) -> Option<u32> {
    (attrs & 0x8000 != 0).then_some(attrs >> 16)
}

const S_IFMT: u32 = 0o170000;
const S_IFLNK: u32 = 0o120000;

fn is_symlink_mode(mode: Option<u32>) -> bool {
    mode.is_some_and(|m| m & S_IFMT == S_IFLNK)
}

#[cfg(test)]
mod path_tests {
    use std::path::Path;

    use super::{safe_path, safe_unix_path};

    #[test]
    fn only_zip_and_7z_names_separate_folders_with_a_backslash() {
        let name = r"system/a\x2db.mount";
        let split = Path::new("system").join("a").join("x2db.mount");
        assert_eq!(safe_path(name).as_deref(), Some(&*split));
        let whole = Path::new("system").join(r"a\x2db.mount");
        assert_eq!(safe_unix_path(name).as_deref(), Some(&*whole));
    }

    #[test]
    fn both_refuse_the_same_names() {
        for name in [
            "../x",
            r"..\x",
            r"a\..\..\x",
            "C:/x",
            r"C:\x",
            "a\0b",
            "",
            "./",
            r"\",
        ] {
            assert_eq!(safe_path(name), None, "{name:?}");
            assert_eq!(safe_unix_path(name), None, "{name:?}");
        }
    }
}

#[cfg(test)]
mod fault_tests {
    use std::io::{self, ErrorKind, Read, Write};

    use super::{Fault, Proof, WrongChecksum, read_fault};

    const ENDS: Proof = Proof { end: true };
    const NO_END: Proof = Proof { end: false };

    /// Each kind of failed read, as the decoders in this build report it:
    /// only data that cannot be decoded is damage.
    #[test]
    fn only_a_decoder_failing_on_its_data_is_damage() {
        let of = |kind: ErrorKind, what: &str| io::Error::new(kind, what.to_string());
        for (e, expected) in [
            (of(ErrorKind::InvalidData, "corrupt"), Some(Fault::Decode)),
            (of(ErrorKind::InvalidInput, "corrupt"), Some(Fault::Decode)),
            (
                of(ErrorKind::UnexpectedEof, "early end"),
                Some(Fault::Decode),
            ),
            (
                of(ErrorKind::InvalidData, "Invalid checksum"),
                Some(Fault::Checksum),
            ),
            (of(ErrorKind::Other, "dist overflow"), Some(Fault::Decode)),
            (
                io::Error::new(ErrorKind::InvalidData, WrongChecksum),
                Some(Fault::Checksum),
            ),
            (
                io::Error::other(sevenz_rust2::Error::ChecksumVerificationFailed),
                Some(Fault::UnitChecksum),
            ),
            (
                io::Error::new(ErrorKind::InvalidInput, bzip2::Error::Data),
                Some(Fault::Decode),
            ),
            (
                io::Error::new(ErrorKind::InvalidInput, bzip2::Error::DataMagic),
                Some(Fault::Decode),
            ),
            // A decoder that could not get memory, as lzma-rust2 reports it
            // from a read, and everything else that is not about the data.
            (of(ErrorKind::OutOfMemory, "dictionary allocation"), None),
            (of(ErrorKind::Other, "anything else"), None),
            (of(ErrorKind::Unsupported, "not built in"), None),
            (of(ErrorKind::Interrupted, "stopped"), None),
            (
                of(ErrorKind::BrokenPipe, "worker threads have shut down"),
                None,
            ),
            (of(ErrorKind::PermissionDenied, "refused"), None),
            (of(ErrorKind::TimedOut, "slow"), None),
            (
                io::Error::new(ErrorKind::InvalidInput, bzip2::Error::Param),
                None,
            ),
            (
                io::Error::new(ErrorKind::InvalidInput, bzip2::Error::Sequence),
                None,
            ),
            (
                io::Error::other(sevenz_rust2::Error::Other("anything".into())),
                None,
            ),
            (
                io::Error::other(sevenz_rust2::Error::PasswordRequired),
                None,
            ),
        ] {
            assert_eq!(read_fault(&e, ENDS), expected, "{e:?}");
        }
        // Where a decoder may say its input ended when it ran out of memory,
        // an early end proves nothing. The other kinds stay what they are.
        let early = of(ErrorKind::UnexpectedEof, "early end");
        assert_eq!(read_fault(&early, NO_END), None);
        let corrupt = of(ErrorKind::InvalidData, "corrupt");
        assert_eq!(read_fault(&corrupt, NO_END), Some(Fault::Decode));
    }

    /// A read the system failed is never damage, whatever kind its error
    /// number maps to: every one carries the number.
    #[test]
    fn a_read_the_system_failed_is_never_damage() {
        for code in 1..200 {
            let e = io::Error::from_raw_os_error(code);
            assert_eq!(read_fault(&e, ENDS), None, "{e:?}");
        }
    }

    /// Only a checksum failure leaves a block's decoder able to go on.
    #[test]
    fn only_a_checksum_failure_lets_a_block_go_on() {
        assert!(Fault::Checksum.goes_on());
        assert!(!Fault::UnitChecksum.goes_on());
        assert!(!Fault::Decode.goes_on());
    }

    fn read_all(mut data: impl Read) -> io::Error {
        let mut out = Vec::new();
        data.read_to_end(&mut out).expect_err("the data is damaged")
    }

    /// What the decoders themselves return for data that does not decode
    /// is what `read_fault` knows them by. A new version of one that words
    /// it differently fails here, not by taking damage for something else.
    #[test]
    fn the_decoders_report_damaged_data_as_expected() {
        // An LZMA2 control byte that is none, on one thread and on several.
        let no_chunk = [0x03u8, 0, 0, 0, 0, 0, 0, 0];
        let e = read_all(lzma_rust2::Lzma2Reader::new(&no_chunk[..], 4096, None));
        assert_eq!(read_fault(&e, ENDS), Some(Fault::Decode), "{e:?}");
        let e = read_all(lzma_rust2::Lzma2ReaderMt::new(
            io::Cursor::new(no_chunk.to_vec()),
            4096,
            None,
            2,
        ));
        assert_eq!(read_fault(&e, ENDS), Some(Fault::Decode), "{e:?}");

        // A deflate block of a type that does not exist.
        let e = read_all(flate2::read::DeflateDecoder::new(&[0x07u8, 0, 0, 0][..]));
        assert_eq!(read_fault(&e, ENDS), Some(Fault::Decode), "{e:?}");

        // Bytes that are no bzip2 stream, and a stream damaged inside.
        let e = read_all(bzip2::read::BzDecoder::new(&[0x55u8; 64][..]));
        assert_eq!(read_fault(&e, NO_END), Some(Fault::Decode), "{e:?}");
        let mut packed = Vec::new();
        let mut w = bzip2::write::BzEncoder::new(&mut packed, bzip2::Compression::fast());
        w.write_all(&b"some text to compress ".repeat(200)).unwrap();
        w.finish().unwrap();
        let middle = packed.len() / 2;
        packed[middle] ^= 0xFF;
        let e = read_all(bzip2::read::BzDecoder::new(&packed[..]));
        assert_eq!(read_fault(&e, NO_END), Some(Fault::Decode), "{e:?}");

        // A stored ZIP entry with one byte changed: every byte comes out,
        // then the zip crate's check fails.
        let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let stored = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file("a.bin", stored).unwrap();
        zip.write_all(&[7u8; 1000]).unwrap();
        let mut bytes = zip.finish().unwrap().into_inner();
        let at = bytes.windows(8).position(|w| w == [7u8; 8]).unwrap();
        bytes[at + 500] ^= 0x01;
        let mut archive = zip::ZipArchive::new(io::Cursor::new(bytes)).unwrap();
        let mut entry = archive.by_index(0).unwrap();
        let mut out = Vec::new();
        let e = entry.read_to_end(&mut out).expect_err("the checksum fails");
        assert_eq!(out.len(), 1000);
        assert_eq!(read_fault(&e, ENDS), Some(Fault::Checksum), "{e:?}");
    }
}

#[cfg(test)]
mod named_tests {
    use super::named_with;

    #[test]
    fn only_the_file_name_and_a_split_number_select_compressed_tar() {
        for (exts, yes, no) in [
            (
                &[".tar.gz", ".tgz", ".taz"][..],
                &["a.tar.gz", "A.TGZ", "a.taz", "a.tar.gz.001", "a.tgz.12"][..],
                &[
                    "a.zip",
                    "a.tar.gz.bak",
                    "a.tar.gz.",
                    "a.gz",
                    "a.tar.bz2.001",
                ][..],
            ),
            (
                &[".tar.bz2", ".tbz2", ".tbz"][..],
                &["a.tar.bz2", "A.TBZ2", "a.tbz", "a.tar.bz2.001", "a.tbz2.12"][..],
                &[
                    "a.zip",
                    "a.tar.bz2.old",
                    "a.tar.bz2.",
                    "a.bz2",
                    "a.tar.gz.001",
                ][..],
            ),
            (
                &[".tar.zst", ".tzst"][..],
                &["a.tar.zst", "A.TZST", "a.tar.zst.001", "a.tzst.12"][..],
                &[
                    "a.zip",
                    "a.tar.zst.old",
                    "a.tar.zst.",
                    "a.zst",
                    "a.tar.gz.001",
                ][..],
            ),
        ] {
            for name in yes {
                assert!(named_with(name, exts), "{name}");
            }
            for name in no {
                assert!(!named_with(name, exts), "{name}");
            }
        }
    }
}
