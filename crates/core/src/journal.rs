//! Progress record that makes an interrupted extraction resumable.
//!
//! ZIP and 7z keep their index at the end of the archive, which is the first
//! thing truncation destroys. So before the first byte is reclaimed the tail
//! of the archive is copied to a side file, and from then on the archive is
//! parsed through a reader that serves the saved tail at its old offsets.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::archive::bound_volume::VolumeBinding;
use crate::archive::names::{NameEncoding, NameMode};
use crate::archive::storage::{self, Storage, Tail};
pub use crate::archive::targz::{StreamPoint, TarAt};
use crate::fsutil;

/// Version 3 added `resume`. A version 2 journal can't hold one, so it reads
/// as is. Older HatchZip builds refuse version 3, which matters: they would
/// delete a half-extracted file whose archive bytes are already freed.
const VERSION: u32 = 3;
/// An extraction that keeps the archive writes version 4, unless a later
/// version below takes over.
/// Builds before `keep` existed refuse it, which matters just as much: they
/// would resume it in place and truncate the archive the user kept. Every
/// other journal stays at version 3, so an older build can still finish it.
const KEEP_VERSION: u32 = 4;
/// An extraction that replaces existing files writes version 5, kept
/// archive or not, unless a later version below takes over. Builds before
/// `replace` existed refuse it: they would delete the person's files at the
/// paths of entries left to do, and a restore would not put the replaced
/// ones back.
const REPLACE_VERSION: u32 = 5;
/// One that keeps some existing files, or both copies of them, writes
/// version 6. A build before that would finish it by deleting the files the
/// person chose to keep.
const CHOOSE_VERSION: u32 = 6;
/// One with names that differ only in case writes version 7. A build before
/// that never asks where it may resume such a run, so on a filesystem that
/// ignores case it would delete an extracted file as its own.
const CASE_VERSION: u32 = 7;
/// One whose archive has folder entries with permissions or times writes
/// version 8, whatever else it does, names that differ only in case included,
/// and keeps them in a side file. A build before that would finish without
/// setting them.
const FOLDERS_VERSION: u32 = 8;
/// One that extracts only selected entries writes version 9, whatever else
/// it does. A build before that would resume it as a whole extraction: it
/// would delete whatever is at the paths of the entries left out, which no
/// check looked at before the run began, and extract them over it.
const SELECT_VERSION: u32 = 9;
/// One allowed to save damaged entries as `.damaged` files and go on writes
/// version 10, whatever else it does. A build before that would finish it
/// without a word about the entries that came out damaged, and would leave
/// the `.damaged` file of a batch that never committed next to the entry it
/// then extracts again.
pub(crate) const DAMAGED_VERSION: u32 = 10;
/// One that extracts into a folder its person goes on using, as a pack's
/// restore does, writes version 11, whatever else it does. A build before
/// that would resume it as an extraction that owns its output: it would
/// delete whatever is at the paths of the entries left to do, and extract
/// over what appears there.
const SHARED_VERSION: u32 = 11;
/// A kept extraction with volumes selected in separate locations. Builds
/// before 0.2.0 wrote it only for RAR sets and refuse it for any other
/// format, without modifying anything.
const SELECTED_KEEP_VERSION: u32 = 12;
/// An in-place extraction with selected volumes records which files it may
/// shorten or remove when it resumes. As with [`SELECTED_KEEP_VERSION`],
/// builds before 0.2.0 refuse it for anything but RAR.
const SELECTED_IN_PLACE_VERSION: u32 = 13;
/// One that reads a ZIP's names that are not UTF-8 as something other than
/// CP437 writes version 14, whatever else it does. A build before that
/// would read them as CP437: it would extract the entries left under other
/// names, go on writing a half-extracted file at a path where none was
/// begun, and leave the files of an uncommitted batch behind.
const NAMES_VERSION: u32 = 14;
/// A journal whose resume point is inside a 7z block is written as version
/// 15, whatever else the run does, for as long as the point is in force.
/// Builds before it know the format name `7z` and would parse the rest: a
/// point they do not know would read as damage, and with a point dropped
/// they would take every file of the block after the first for output of a
/// crashed batch, and delete it, while the archive bytes those files came
/// from are already freed. Once the block commits the point goes, and the
/// journal is written as the version its other fields need.
const SEVENZ_POINT_VERSION: u32 = 15;
/// A run whose front end deletes the archive itself
/// ([`Journal::leave_archive`]) is written as version 16 from its first
/// journal to its last, whatever else it does, a 7z point included. Builds
/// before it would ignore `leave_archive`: once every entry is out they
/// would delete the file by its path and the journal with it, while the
/// front end that owns the file still has to be told.
const LEAVE_ARCHIVE_VERSION: u32 = 16;
/// A resume point inside an xz block or a zstd frame, whose decoder state is
/// in a snapshot file (`Paths::state`), is written as version 17 for as long
/// as it is in force, as a 7z point is written as 15. Builds before it know
/// `tar.xz` and `tar.zst` and would read the point as a block or frame
/// header at an offset inside its data, while the archive bytes before it,
/// that header among them, are already freed.
pub(crate) const INSIDE_POINT_VERSION: u32 = 17;
/// A run left to its front end ([`LEAVE_ARCHIVE_VERSION`]) whose resume
/// point is inside an xz block or a zstd frame is written as version 18
/// while the point is in force. 0.2.0 reads version 16, and would take such
/// a point for a block or frame header; it refuses 18 as newer.
pub(crate) const LEAVE_INSIDE_VERSION: u32 = 18;
/// A run where an explicit `--name-encoding` decoded unflagged non-ASCII ZIP
/// names whose bytes were valid UTF-8 writes version 19, whatever else it
/// does. Builds before it would ignore `names_explicit` and leave those names
/// as UTF-8 on resume, splitting the output across two paths.
const EXPLICIT_NAMES_VERSION: u32 = 19;
/// A run that renames entries (opt-in `--rename-trailing`, or Android's
/// automatic renaming when `leave_archive` is not set) writes version 20,
/// except at a solid RAR point or when left to its front end. Builds before
/// it on Linux or macOS would ignore `renamed` and resume trailing-space/dot
/// entries under their original names, splitting the output and missing
/// uncommitted or streamed files.
const RENAMED_VERSION: u32 = 20;
// Older readers can move a file that appeared after the journal was
// written without recording it among the copies to put back.
const MERGE_VERSION: u32 = 21;
// Older builds could replay pending links onto originals restored between runs.
const PENDING_TARGETS_VERSION: u32 = 22;
// Older readers can link to a changed target and discard a skipped
// reference's original file when settling replacements.
const RAR_REFERENCE_VERSION: u32 = 23;
// Older readers would overwrite edits without checking the extracted copy.
const SKIP_OUTPUTS_VERSION: u32 = 24;
/// A solid RAR records its volumes at version 25 from the first save
/// until the volumes are deleted ([`Journal::volumes_out`]). Builds before it know
/// the format `rar` and would read the archive from its start, which is
/// already freed, and delete volumes that are not the run's.
pub(crate) const RAR_POINT_VERSION: u32 = 25;
/// The same for a run left to its front end ([`LEAVE_ARCHIVE_VERSION`]).
pub(crate) const LEAVE_RAR_VERSION: u32 = 26;
const READABLE: [u32; 25] = [
    2,
    3,
    4,
    5,
    6,
    7,
    8,
    9,
    DAMAGED_VERSION,
    SHARED_VERSION,
    SELECTED_KEEP_VERSION,
    SELECTED_IN_PLACE_VERSION,
    NAMES_VERSION,
    SEVENZ_POINT_VERSION,
    LEAVE_ARCHIVE_VERSION,
    INSIDE_POINT_VERSION,
    LEAVE_INSIDE_VERSION,
    EXPLICIT_NAMES_VERSION,
    RENAMED_VERSION,
    MERGE_VERSION,
    PENDING_TARGETS_VERSION,
    RAR_REFERENCE_VERSION,
    SKIP_OUTPUTS_VERSION,
    RAR_POINT_VERSION,
    LEAVE_RAR_VERSION,
];
/// What an extraction of a native split ZIP keeps at `<stem>.zip.hatchzip`
/// while it runs. Builds before split ZIP support take `<stem>.zip` for a
/// ZIP that is one file and look for its journal there, so they find this
/// and refuse it as a newer journal, instead of extracting the last segment
/// on its own and cutting away the index the rest of the set needs. Builds
/// that know split ZIPs open the set from its `.z01` and never read it.
/// A split ZIP whose central directory uses fixed-slot ZIP64 (`0x0001`)
/// records that disagree with the compact reading writes version 27 (placed
/// after versions 22..=26 on `main`). Older builds read compact offsets and
/// could treat an unextracted entry as already past `committed_len` and free it.
const FIXED_ZIP64_VERSION: u32 = 27;
const STUB_VERSION: u32 = 1000;

#[derive(Serialize, Deserialize, Clone)]
pub struct Link {
    pub path: PathBuf,
    pub target: PathBuf,
    #[serde(rename = "hard")]
    pub kind: LinkKind,
    /// Set in the same commit as the RAR target, which can be a later
    /// batch than the reference itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_hash: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_mtime: Option<std::time::SystemTime>,
}

impl Link {
    pub(crate) fn reference(item: &crate::archive::Item, target: &Path) -> Self {
        let copy = matches!(item.kind, crate::archive::Kind::FileCopy(_));
        Self {
            target_hash: None,
            copy_mode: if copy { item.mode } else { None },
            copy_mtime: if copy { item.mtime } else { None },
            path: item.path.clone(),
            target: target.to_owned(),
            kind: if copy { LinkKind::Copy } else { LinkKind::Hard },
        }
    }
}

// Preserve the boolean in existing journals. Older readers refuse null
// instead of turning an independent copy into a hard link.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Option<bool>", into = "Option<bool>")]
pub enum LinkKind {
    Symbolic,
    Hard,
    Copy,
}

impl From<Option<bool>> for LinkKind {
    fn from(hard: Option<bool>) -> Self {
        match hard {
            Some(false) => Self::Symbolic,
            Some(true) => Self::Hard,
            None => Self::Copy,
        }
    }
}

impl From<LinkKind> for Option<bool> {
    fn from(kind: LinkKind) -> Self {
        match kind {
            LinkKind::Symbolic => Some(false),
            LinkKind::Hard => Some(true),
            LinkKind::Copy => None,
        }
    }
}

/// Where extraction of a large file can pick up again after a crash. Its
/// output up to `written` is flushed to disk, and the archive bytes before
/// the one holding `bit` may already be freed, so this is the only way back.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Resume {
    /// The unit, by the offset it starts at.
    pub unit: u64,
    /// Bytes of output in `<name>.hatchzip-part`, flushed. Anything the file
    /// holds past this was written after the point and is thrown away.
    pub written: u64,
    /// Where decoding restarts, in bits from the start of the archive. Deflate
    /// and bzip2 blocks can stop between two bytes.
    pub bit: u64,
    /// CRC-32 of the first `written` bytes of output. Unused for a
    /// compressed tar, whose checksums are per gzip member or bzip2 stream, in `stream`.
    pub crc: u32,
    /// For a compressed tar, where one stream holds every entry: the
    /// decoder's and the tar parser's state at `bit`. `written` is then how
    /// much of the entry being extracted is in its part file, if the point
    /// lies inside a file. Older builds don't know the format and refuse the
    /// journal before reading this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<Box<StreamPoint>>,
}

/// An entry the run could not decode and did not stop at: see
/// [`crate::session::skip_damaged`]. Its bytes in the archive are cut like
/// any other entry's once the batch commits, so this record and the file it
/// names are all that is left of it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DamagedEntry {
    /// As the archive names it, relative to the output folder.
    pub path: PathBuf,
    /// The size the archive records for it.
    pub size: u64,
    /// How many bytes decoded, saved as `<path>.damaged`. With none, no
    /// file was written.
    pub saved: u64,
    pub why: Damage,
    /// Before an entry is given up on it is decoded a second time and has
    /// to fail the same way. An entry extracted while its archive bytes
    /// were freed behind it can only be decoded again from its last resume
    /// point, which is this many bytes into it: what came before was
    /// written from data the archive no longer holds, and was not looked at
    /// again. Zero for every other entry, which is decoded again whole.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reread_from: u64,
    /// The file names of the parts of a split set its data lay in: one
    /// where the damage is pinned to a part, several where the data reaches
    /// across them and nothing tells which holds it. Empty for an archive
    /// in one file, and in a journal written before this was recorded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<String>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl DamagedEntry {
    /// One line about the entry for a person: what was saved of it and
    /// where, and why no more.
    pub fn line(&self) -> String {
        let path = self.path.display();
        let why = match self.why {
            Damage::Checksum => "the data does not match its checksum, so part of it is wrong",
            // A decoder can hand out every byte and fail only then.
            Damage::Decode if self.saved == self.size && self.size > 0 => {
                "its data did not decode without a fault to the end"
            }
            Damage::Decode => "its data could not be decoded past that point",
            Damage::AfterDamage => "it follows a damaged entry in the same solid block",
        };
        let again = match self.reread_from {
            0 => String::new(),
            from => format!(
                "; only what follows byte {from} of it was decoded a second time, since the \
                 archive data before that was already released"
            ),
        };
        let again = match self.parts.as_slice() {
            [] => again,
            [one] => format!("{again}; its data was in {one}"),
            [first, .., last] => format!(
                "{again}; its data reached across {first} to {last}, and which of them held the \
                 damage cannot be told"
            ),
        };
        if self.saved == 0 {
            return format!(
                "{path}: nothing saved of {} bytes ({why}{again})",
                self.size
            );
        }
        let saved = match self.saved == self.size {
            true => format!("all {} bytes", self.size),
            false => format!("{} of {} bytes", self.saved, self.size),
        };
        format!(
            "{path}: {saved} saved as {} ({why}{again})",
            crate::engine::damaged_path(&self.path).display()
        )
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Damage {
    /// Every byte decoded, but the result does not match its checksum, so
    /// some of it is wrong and nothing says which part.
    Checksum,
    /// Decoding stopped before the end of the entry.
    Decode,
    /// It follows a damaged entry in a solid block, which decodes only in
    /// order.
    AfterDamage,
}

#[derive(Serialize, Deserialize)]
pub struct Journal {
    /// Stable across atomic journal replacements, unlike the journal inode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_id: Option<String>,
    pub version: u32,
    pub format: String,
    /// Every part of the archive with its original length.
    pub parts: Vec<(PathBuf, u64)>,
    /// Current paths confirmed by the profile, with the original lengths.
    #[serde(skip)]
    pub(crate) volume_locations: Vec<(PathBuf, u64)>,
    pub tail_start: u64,
    pub tail_crc: u32,
    pub output: PathBuf,
    pub total_size: u64,
    /// The archive is truncated to this once the latest batch is committed.
    /// Every unit starting at or after it is done.
    pub committed_len: u64,
    /// Links are made last, so nothing extracted can be written through one
    /// and every hard link's target already exists.
    pub links: Vec<Link>,
    /// This writer clears durable links before putting back any originals.
    /// An older writer could leave those links listed during settlement.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub links_retired_before_settle: bool,
    /// Only these originals were chosen for deletion after extraction.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) discard_backups: std::collections::BTreeMap<PathBuf, crate::platform::Identity>,
    /// Committed copies that Skip may discard when putting originals back.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) skip_outputs: crate::replace::SkipOutputs,
    /// The large file being extracted while its archive bytes are freed, if
    /// one is in progress. It always belongs to the highest uncommitted unit.
    #[serde(default)]
    pub resume: Option<Resume>,
    /// Every unit was extracted and the final commit was journaled: only the
    /// archive's removal and the links are left. A compressed stream lands
    /// here with its archive punched up to its last resume point, so it no
    /// longer parses from its start and must not be read again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
    /// Set while `restore` turns the archive back into a normal one: the
    /// bytes it overwrites below `committed_len`, so that an interrupted
    /// restore can be undone by putting them back and cutting off whatever it
    /// appended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restoring: Option<Vec<(u64, Vec<u8>)>>,
    /// The extraction keeps the archive: nothing is truncated, punched or
    /// deleted, and `committed_len` only records progress. A resume keeps
    /// it too, whatever it is asked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep: bool,
    /// The extraction replaces files that were in the output folder before
    /// it started; see [`crate::replace`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace: Option<Replace>,
    /// The input of an in-place merge, including the samples for this cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) merge_input: Option<HeldIdentity>,
    /// Creation records do not claim that file contents are durable.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) owned: crate::ownership::Files,
    /// Reservations for this batch only, saved before creating any empty files.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) staging: crate::ownership::Staging,
    /// Reserved names for links and for the final comparison pass.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) link_stages: crate::ownership::Staging,
    /// A retry must not mistake a restored original for a published reference.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) skipped_references: std::collections::BTreeSet<PathBuf>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) settling: crate::ownership::Staging,
    /// The folders, inside the output, where entries' names differ only in
    /// case. A resume and a restore ask about them again, not trusting the
    /// answer from when the run began; see [`crate::session::check_recorded_case`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub case_folders: Vec<PathBuf>,
    /// Some of those names go outside ASCII, so a system that normalizes
    /// names may take them for one file, whatever its filesystem says about
    /// case. Asked again for the same reason.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub case_beyond_ascii: bool,
    /// The archive's folder entries are saved in their own file, set once
    /// every file and link is made; see [`crate::folders`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folders: Option<crate::folders::Saved>,
    /// Every link is made and every put-back file settled: only the folders
    /// and the cleanup are left, and a resume does just that. Making a link
    /// again would need write permission on its folder, which the folder's
    /// own mode may have taken away by then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub folders_left: bool,
    /// Only these entries, and everything inside the folders among them,
    /// are extracted, always with the archive kept. A resume continues the
    /// same selection, whatever it is asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Vec<PathBuf>>,
    /// The output folder is not the run's own: its person may put files in
    /// it while the run goes on, so nothing at the path of an entry is the
    /// run's to delete or to write over. See [`crate::session::reconcile`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    /// A run of this extraction was allowed to save damaged entries as
    /// `.damaged` files and go on. Nothing was at those names when it was
    /// allowed, so one at the path of an entry left to do is the
    /// extraction's own, to delete with the rest of an uncommitted batch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_damaged: bool,
    /// The entries saved so, in the order their batches committed. Kept to
    /// the end, so the run that completes the extraction reports them all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub damaged: Vec<DamagedEntry>,
    /// What a ZIP's names that are not UTF-8 are read as, when that is not
    /// CP437 (or when [`Self::names_explicit`] is set). Every run of the
    /// extraction reads them so; see [`NAMES_VERSION`] and
    /// [`EXPLICIT_NAMES_VERSION`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names: Option<NameEncoding>,
    /// Whether an explicit `--name-encoding` decoded unflagged non-ASCII ZIP
    /// names whose bytes were valid UTF-8; see [`EXPLICIT_NAMES_VERSION`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub names_explicit: bool,
    /// For an archive handed over open, the file a resume, restore or
    /// finish works on, once [`HeldIdentity::check`] said it is the one
    /// this journal was written for. Nothing is then opened by name.
    #[serde(skip)]
    pub(crate) held: Option<Held>,
    /// Loaded from a held run's progress files ([`Paths::held`]): its
    /// archive is only ever reached through [`Self::held`].
    #[serde(skip)]
    pub(crate) held_run: bool,
    /// The front end deletes the archive itself, as an app holding only a
    /// descriptor must: the run ends at [`Journal::emptied`] instead of
    /// deleting it. Only for an archive in one file, never with `keep` or
    /// `shared`. See [`LEAVE_ARCHIVE_VERSION`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub leave_archive: bool,
    /// Every entry is extracted and durable, the links and folders are set,
    /// and the archive holds no byte any more. Only deleting it, which is the
    /// front end's, and then the progress files
    /// ([`crate::engine::finish_emptied`]) are left.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub emptied: bool,
    /// Full header identities until the first point or final commit replaces them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rar_initial: Option<crate::archive::rar_volumes::Volumes>,
    /// Every file of a solid RAR set that was freed as it was extracted is
    /// out, and its volumes are left to delete: what tells the run's own
    /// from others under their names. Written with the last commit, in
    /// place of the resume point that held it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volumes_out: Option<crate::archive::rar_volumes::Volumes>,
    /// Entries extracted under another name than the archive's
    /// ([`crate::renames::Renames`]): the archive's path and the name its last
    /// part gets, from Android's automatic renaming or opt-in
    /// `--rename-trailing`. A resume and a restore use these, never names
    /// chosen again. Written at [`RENAMED_VERSION`] unless a RAR point or `leave_archive`
    /// keeps its own version.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renamed: Vec<(PathBuf, String)>,
    /// Whether the extraction was started with trailing space/dot renaming
    /// enabled (`--rename-trailing`). Recorded even when no entry needed
    /// renaming so resuming with the flag on a run that began without it is
    /// always refused, while re-running the same command on an archive with no
    /// trailing spaces or dots succeeds. No version of its own: when `renamed`
    /// is empty an older build extracts the same names, and when `renamed` is
    /// non-empty [`RENAMED_VERSION`] already applies.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rename_trailing: bool,
    /// The folders this run creates, recorded before it creates any (see
    /// [`crate::folders::made`]): the empty path for the output folder
    /// itself, or the highest new folder of each branch inside it. A
    /// restore removes those of them left empty, and no other folder. No
    /// version of its own: a build without it never removes a folder, and
    /// resumes and finishes the run as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub made: Vec<PathBuf>,
    /// Whether this split ZIP's central directory uses fixed-slot ZIP64
    /// (`0x0001`) values that disagree with the compact reading; see
    /// [`FIXED_ZIP64_VERSION`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fixed_zip64: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Replace {
    /// A merged set keeps both unless the two files still match at
    /// settlement. Only readers of MERGE_VERSION can resume it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub merge: bool,
    /// Every file at the path of an entry left to do is in the replaced
    /// files folder. Until then nothing is extracted, so whatever sits at
    /// those paths is still the person's.
    pub moved: bool,
    /// Existing files, relative to the output, that go back over what was
    /// extracted at their paths once the extraction completes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep: Vec<PathBuf>,
    /// Existing files that go back to their paths once the extraction
    /// completes, with the extracted copy renamed beside them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub both: Vec<PathBuf>,
}

impl Replace {
    pub(crate) fn without_skipped(
        &self,
        skipped: &std::collections::BTreeSet<PathBuf>,
    ) -> std::borrow::Cow<'_, Self> {
        if skipped.is_empty() {
            return std::borrow::Cow::Borrowed(self);
        }
        let mut choices = self.clone();
        choices.keep.retain(|p| !skipped.contains(p));
        choices.both.retain(|p| !skipped.contains(p));
        std::borrow::Cow::Owned(choices)
    }

    fn chose(&self) -> bool {
        !self.keep.is_empty() || !self.both.is_empty()
    }
}

/// Whether `path` holds a stub journal; see [`STUB_VERSION`].
fn is_stub(path: &Path) -> bool {
    #[derive(Deserialize)]
    struct Versioned {
        version: u32,
    }
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Versioned>(&b).ok())
        .is_some_and(|v| v.version == STUB_VERSION)
}

pub struct Paths {
    /// The first volume of the archive the side files belong to.
    pub archive: PathBuf,
    pub journal: PathBuf,
    pub tail: PathBuf,
    pub folders: PathBuf,
    /// For a native split ZIP, where its stub journal goes, next to its
    /// `.zip`; see [`STUB_VERSION`].
    pub stub: Option<PathBuf>,
    /// For an archive handed over open, what tells it from another file
    /// when the run is taken up again; see [`HeldIdentity`] and
    /// [`Self::held`]. `None` for an archive opened by path.
    pub identity: Option<PathBuf>,
    /// The two files a decoder state is saved to for a resume point inside
    /// an xz block or a zstd frame, used in turn so that the one the journal
    /// names is never the one being written.
    pub state: [PathBuf; 2],
}

impl Paths {
    pub fn for_archive(archive: &Path) -> Self {
        let with = |suffix: &str| {
            let mut s = archive.as_os_str().to_owned();
            s.push(suffix);
            PathBuf::from(s)
        };
        let stub = storage::split_zip_last(archive).map(|last| {
            let mut s = last.into_os_string();
            s.push(".hatchzip");
            PathBuf::from(s)
        });
        Self {
            archive: archive.to_path_buf(),
            journal: with(".hatchzip"),
            tail: with(".hatchzip-tail"),
            folders: with(".hatchzip-folders"),
            stub,
            identity: None,
            state: [with(".hatchzip-state-0"), with(".hatchzip-state-1")],
        }
    }

    /// The progress files of an archive handed over open, called `name`,
    /// in `dir`: a folder of the front end's own that holds nothing else,
    /// such as `runs/<run-id>` in the app's state folder. Only the front
    /// end writes there, so a journal found in it is the front end's, and
    /// no extraction by path ever looks there.
    pub fn held(name: &Path, dir: &Path) -> Self {
        Self {
            archive: name.to_path_buf(),
            journal: dir.join("journal"),
            tail: dir.join("tail"),
            folders: dir.join("folders"),
            stub: None,
            identity: Some(dir.join("identity")),
            state: [dir.join("state-0"), dir.join("state-1")],
        }
    }

    /// Whether these are the archive's own progress files, the ones next to
    /// it. Only a run keeping them there is noted in [`crate::chosen`]. One
    /// keeping its journal in a folder of its own, like a drag out of the
    /// app's window, is never resumed: with no record its journal is refused
    /// (see [`crate::session::check_output`]), and a record of its folder
    /// could only vouch for a journal planted next to the archive naming it.
    pub fn beside_archive(&self) -> bool {
        fsutil::same_path(&self.journal, &Self::for_archive(&self.archive).journal)
    }

    /// Writes the stub journal of a native split ZIP's extraction. Only over
    /// a stub an earlier run left: see [`Self::check_stub`].
    fn write_stub(&self) -> Result<()> {
        let Some(stub) = &self.stub else {
            return Ok(());
        };
        self.check_stub()?;
        let json = serde_json::to_vec(&serde_json::json!({
            "version": STUB_VERSION,
            "split_zip": self.archive,
        }))?;
        if is_stub(stub) {
            return fsutil::write_atomic(stub, &json);
        }
        {
            use std::io::Write;
            let mut f = crate::platform::create_new_no_follow(stub)
                .with_context(|| format!("creating {}", stub.display()))?;
            f.write_all(&json)?;
            f.sync_all()?;
        }
        fsutil::sync_dir(stub.parent().unwrap_or(Path::new(".")))
    }

    /// Refuses a native split ZIP whose stub name holds anything but a stub:
    /// the journal of an extraction of its `.zip` opened on its own, before
    /// the other parts were next to it. A stub written over it would lose
    /// the only record of what that run extracted and freed.
    pub fn check_stub(&self) -> Result<()> {
        let Some(stub) = &self.stub else {
            return Ok(());
        };
        match fs::symlink_metadata(stub) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("reading {}", stub.display())),
            Ok(_) if is_stub(stub) => Ok(()),
            Ok(_) => {
                let last = stub.with_extension("");
                bail!(
                    "{} already has an extraction in progress that opened it on its own, and {} \
                     is its journal. To resume that one, move the other parts of the split ZIP \
                     out of the folder and open {}; or delete {} if no extraction of it is in \
                     progress. Nothing was modified",
                    last.display(),
                    stub.display(),
                    last.display(),
                    stub.display()
                )
            }
        }
    }

    /// Removes the stub journal, if that is what is at its name: a journal
    /// of a `.zip` of the same name extracted on its own stays.
    pub fn remove_stub(&self) -> Result<()> {
        let Some(stub) = &self.stub else {
            return Ok(());
        };
        if is_stub(stub) {
            match fs::remove_file(stub) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    return Err(e).with_context(|| format!("removing {}", stub.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn exists(&self) -> bool {
        self.journal.exists()
    }

    /// Whether any progress file is at its name: the journal, its tail or
    /// folder list, or a split ZIP's stub. A link counts, even a dangling
    /// one.
    pub fn any_exist(&self) -> bool {
        [&self.journal, &self.tail, &self.folders]
            .into_iter()
            .chain(&self.state)
            .chain(&self.stub)
            .chain(&self.identity)
            .any(|p| fs::symlink_metadata(p).is_ok())
    }

    pub fn remove(&self) -> Result<()> {
        // Another run's record would be lost, and it can't be resumed.
        if self.beside_archive() {
            crate::chosen::forget(&self.archive);
        }
        // The journal goes before the tail: a journal left behind without
        // its tail cannot be loaded, while a tail left behind is never
        // read again, since nothing points at it. The stub is last for a
        // different reason: until the journal is gone, an older build must
        // not take the `.zip` for a whole archive.
        remove_one(&self.journal)?;
        // Its folder too: a crash before the tail goes must not leave the
        // journal's name behind, which a power cut could do if only the
        // file's own entry reached the disk.
        fsutil::sync_dir(self.journal.parent().unwrap_or(Path::new(".")))?;
        crate::engine::crash_point("removed-journal");
        for p in [&self.tail, &self.folders].into_iter().chain(&self.state) {
            remove_one(p)?;
        }
        // Last: a fresh run writes it again before its journal.
        if let Some(identity) = &self.identity {
            remove_one(identity)?;
        }
        self.remove_stub()
    }
}

/// What a run on an archive handed over open records about the file before
/// it changes it, so that a later run handed a file can tell whether it is
/// the same one. The front end reopens the document it recorded; this
/// checks what it got, in the order `docs/android.md` gives, and refuses on
/// the first field that does not match. A path-based merge uses the same
/// checks and also compares the device number. Android's shared storage
/// can give a document handed over open another device number on restart.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct HeldIdentity {
    /// The inode number, or the file ID on Windows.
    file: u64,
    /// The device or volume number, compared only for path-based merges.
    volume: u64,
    /// The archive's first bytes as they were, which survive the cuts from
    /// the end; see [`VolumeBinding`].
    binding: VolumeBinding,
    /// Bytes near where the run has got to, which nothing changes until the
    /// journal moves on: just below the cut, or just past a stream's resume
    /// point (see [`near_range`]). The first bytes say nothing about a file
    /// that only shares them with the archive, nor about a compressed tar
    /// streamed from its first byte. Written again before every journal
    /// save that moves the cut or the resume point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    near: Option<Sample>,
    /// Up to 16 KiB just above the cut, the bytes a commit is about to cut
    /// away, sampled with it. A file the run left is either cut where this
    /// starts or still holds all of it, so a longer file must hold these
    /// bytes: when the cut is near the start, the first bytes and `near`
    /// cover little, and a newer file that shares them would otherwise be
    /// cut to the old length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    above: Option<Sample>,
    /// For a split set, each volume after the first: its file number and
    /// a binding of its first bytes, which the cuts from the end leave as
    /// they were for as long as the volume holds anything the run needs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    later: Vec<LaterVolume>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct LaterVolume {
    file: u64,
    binding: VolumeBinding,
}

/// Bytes of the archive and their SHA-256.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct Sample {
    at: u64,
    len: u64,
    sha256: [u8; 32],
}

impl Sample {
    /// This sample and where it ends, if that is within `original`, the
    /// archive's length before the run. The record is a file, which can say
    /// anything, so the end need not even fit a `u64`.
    fn within(&self, original: u64) -> Option<(&Self, u64)> {
        let end = self.at.checked_add(self.len)?;
        (end <= original).then_some((self, end))
    }
}

/// How much [`HeldIdentity::near`] covers.
const NEAR: u64 = 16 * 1024;

/// Where [`HeldIdentity::near`] samples for a journal in this state. Below
/// the cut nothing is changed, except the bytes a streamed unit frees, which
/// all lie below its resume point and at or above the unit's start. `None`
/// where nothing unchanged is left near: past the last commit when the first
/// unit starts the archive.
fn near_range(
    keep: bool,
    original: u64,
    committed: u64,
    resume: Option<&Resume>,
) -> Option<(u64, u64)> {
    let below = |at: u64| (at.saturating_sub(NEAR), at);
    let (start, end) = if keep {
        below(original)
    } else if let Some(r) = resume {
        let start = r.bit / 8;
        let past = (start, committed.min(start.saturating_add(NEAR)));
        // A point at the end of its unit leaves nothing past it below the
        // cut; what lies below the unit is untouched.
        if past.0 < past.1 { past } else { below(r.unit) }
    } else {
        below(committed)
    };
    (start < end).then_some((start, end))
}

/// The held archive a journal's run works on once
/// [`HeldIdentity::check`] accepted it, with what it was checked against,
/// which is asked again under the run's lock ([`Journal::reopen_storage`]).
pub(crate) struct Held {
    pub(crate) file: fs::File,
    pub(crate) identity: HeldIdentity,
    /// Where the journal and the identity record were read from, to read
    /// again under the lock.
    pub(crate) journal_at: PathBuf,
    pub(crate) identity_at: PathBuf,
    /// For a split set, the volumes after the first, `None` for one the
    /// run emptied and the front end deleted.
    pub(crate) later: Vec<Option<fs::File>>,
    /// The run folder's lock ([`Paths::lock_run`]), for a writable open:
    /// no other run, and no discard, works on these progress files while
    /// this journal does.
    pub(crate) _run_lock: Option<crate::platform::Exclusive>,
}

impl HeldIdentity {
    pub(crate) fn capture(storage: &Storage) -> Result<Self> {
        let (id, binding) = storage.held_identity()?;
        let original = storage.original_len();
        let later = storage
            .held_later_identities()?
            .into_iter()
            .map(|(id, binding)| LaterVolume {
                file: id.file,
                binding,
            })
            .collect();
        let mut identity = Self {
            file: id.file,
            volume: id.volume,
            binding,
            near: None,
            above: None,
            later,
        };
        identity.near = identity.sample(storage, near_range(false, original, original, None))?;
        Ok(identity)
    }

    fn capture_merge(storage: &Storage) -> Result<Self> {
        let mut identity = Self::capture(storage)?;
        // Ordinary split archives open later volumes by name on demand.
        for part in storage.parts().iter().skip(1) {
            let file = crate::platform::open_read_no_follow(&part.path)
                .with_context(|| format!("identifying {}", part.path.display()))?;
            identity.later.push(LaterVolume {
                file: crate::platform::file_identity(&file)?.file,
                binding: VolumeBinding::capture(&file)?,
            });
        }
        Ok(identity)
    }

    fn sample(&self, storage: &Storage, range: Option<(u64, u64)>) -> Result<Option<Sample>> {
        let Some((at, end)) = range else {
            return Ok(None);
        };
        // Only the first volume is sampled: the others are told apart by
        // their own number and first bytes ([`Self::later`]).
        if end > storage.parts()[0].len {
            return Ok(None);
        }
        let mut bytes = vec![0; (end - at) as usize];
        storage.read_first_at(&mut bytes, at)?;
        Ok(Some(Sample {
            at,
            len: end - at,
            sha256: Sha256::digest(&bytes).into(),
        }))
    }

    /// Samples [`Self::near`] again for `journal` as it is about to be
    /// saved, and writes the record. Before the journal save: until it
    /// lands, the bytes sampled are unchanged under the journal before it
    /// too, since the cut and the resume point only move on.
    pub(crate) fn note(paths: &Paths, storage: &Storage, journal: &Journal) -> Result<()> {
        let mut identity = Self::load(paths)?;
        let range = near_range(
            journal.keep,
            journal.parts[0].1,
            journal.committed_len,
            journal.resume.as_ref(),
        );
        // Nothing near is left only past the last commit, where the sample
        // before still guards the archive until that journal lands, and
        // after it is either still there or cut away with the rest.
        let mut changed = false;
        if let Some(near) = identity.sample(storage, range)? {
            identity.near = Some(near);
            changed = true;
        }
        // At a commit the bytes past the new cut are still there; at a
        // stream point the last commit already cut them, and the sample it
        // took stands.
        let cut = journal.committed_len;
        let end = storage
            .first_len()?
            .min(journal.parts[0].1)
            .min(cut.saturating_add(NEAR));
        if let Some(above) = identity.sample(storage, (cut < end).then_some((cut, end)))? {
            identity.above = Some(above);
            changed = true;
        }
        if changed {
            identity.save(paths)?;
        }
        // Between the record and the journal save it goes before.
        crate::engine::crash_point("held-noted");
        Ok(())
    }

    /// Records `bytes`, which a restore is about to append at the cut
    /// `at`, as what lies above the cut.
    pub(crate) fn note_append(&mut self, at: u64, bytes: &[u8]) {
        let n = bytes.len().min(NEAR as usize);
        self.above = Some(Sample {
            at,
            len: n as u64,
            sha256: Sha256::digest(&bytes[..n]).into(),
        });
    }

    pub(crate) fn save(&self, paths: &Paths) -> Result<()> {
        let at = paths
            .identity
            .as_ref()
            .context("an archive handed over open needs Paths::held")?;
        fsutil::write_atomic(at, &serde_json::to_vec(self)?)
            .with_context(|| format!("writing {}", at.display()))
    }

    pub(crate) fn load(paths: &Paths) -> Result<Self> {
        let at = paths
            .identity
            .as_ref()
            .context("an archive handed over open needs Paths::held")?;
        let bytes = fs::read(at).with_context(|| format!("reading {}", at.display()))?;
        serde_json::from_slice(&bytes).with_context(|| format!("{} is damaged", at.display()))
    }

    /// Whether `file` is the archive `journal` was written for, as far as
    /// what is left of it can tell.
    pub(crate) fn check(&self, file: &fs::File, journal: &Journal) -> Result<()> {
        let name = paths_name(journal);
        let not_it = |why: String| {
            anyhow!(
                "{name} is not the file this extraction began on: {why}. Open the archive the \
                 extraction began on to continue it, or discard the extraction. Nothing was \
                 modified"
            )
        };
        let reading = || format!("reading {name}");
        let id = crate::platform::file_identity(file).with_context(reading)?;
        if journal.merge_input.is_some() && id.volume != self.volume {
            return Err(not_it("it is on a different volume".into()));
        }
        if id.file != self.file {
            return Err(not_it(format!(
                "its file number is {}, not {}",
                id.file, self.file
            )));
        }
        if crate::platform::file_link_count(file).with_context(reading)? != 1 {
            return Err(not_it("it has another hard link".to_string()));
        }
        let original = journal.parts[0].1;
        let committed = journal.committed_len.min(original);
        let len = file.metadata().with_context(reading)?.len();
        // A crash between a journal save and the cut that follows leaves
        // the archive longer than the journal's length, never shorter. An
        // interrupted restore may have appended past it.
        // A kept archive is never cut, finished or not.
        let (low, high) = if journal.keep {
            (original, original)
        } else if journal.done {
            (0, original)
        } else if journal.restoring.is_some() {
            (committed, u64::MAX)
        } else {
            (committed, original)
        };
        if !(low..=high).contains(&len) {
            let expected = match (low, high) {
                (l, h) if l == h => format!("{l} bytes"),
                (l, u64::MAX) => format!("at least {l} bytes"),
                (l, h) => format!("between {l} and {h} bytes"),
            };
            return Err(not_it(format!("its length is {len} bytes, not {expected}")));
        }
        // The bytes nothing has changed yet: below the cut, and below the
        // unit whose archive bytes are freed as it streams. None are left
        // once every unit is out, or while a compressed stream that starts
        // the archive is half extracted; the sample near the resume point
        // covers that one.
        let unchanged = if journal.keep {
            original
        } else if journal.done {
            0
        } else {
            journal_unchanged(journal)
        };
        let n = unchanged.min(len).min(VolumeBinding::SAMPLED as u64);
        if n > 0 {
            let start = read_original(file, 0, n, journal).with_context(reading)?;
            if !self.binding.matches_start(&start) {
                return Err(not_it(
                    "its first bytes are not the ones the extraction began with".to_string(),
                ));
            }
        }
        if let Some((near, end)) = self.near.as_ref().and_then(|n| n.within(original)) {
            // Emptied after its last commit, as a run that gets to the end
            // leaves it: there is nothing left to compare, and nothing is
            // cut any more.
            let emptied = journal.done && !journal.keep && len < end;
            if !emptied {
                if len < end {
                    return Err(not_it(format!(
                        "its length is {len} bytes, shorter than the {end} the extraction left"
                    )));
                }
                let bytes =
                    read_original(file, near.at, near.len, journal).with_context(reading)?;
                if <[u8; 32]>::from(Sha256::digest(&bytes)) != near.sha256 {
                    return Err(not_it(format!(
                        "its bytes at {} are not the ones the extraction left there",
                        near.at
                    )));
                }
            }
        }
        // Above the cut: the bytes the last commit was about to cut, or
        // while a restore is under way the index it appends there. The
        // archive emptied after its last commit holds nothing there. Only
        // the first volume of a split set is sampled.
        if let Some((above, end)) = self.above.as_ref().and_then(|a| a.within(original))
            && len > above.at
        {
            if len >= end {
                let bytes =
                    read_original(file, above.at, above.len, journal).with_context(reading)?;
                if <[u8; 32]>::from(Sha256::digest(&bytes)) != above.sha256 {
                    return Err(not_it(format!(
                        "its bytes at {} are not the ones the extraction left past its cut",
                        above.at
                    )));
                }
            } else if journal.restoring.is_none() {
                // A restore killed while appending may have written part
                // of it; nothing else leaves the file there.
                return Err(not_it(format!(
                    "its length is {len} bytes, neither {} nor at least {end} bytes as the \
                     extraction left it",
                    above.at
                )));
            }
        }
        Ok(())
    }
}

impl HeldIdentity {
    /// [`Self::check`] for the volumes after the first of a split set,
    /// `later` in order. One that still holds bytes the run needs must be
    /// there and be the volume the run began on. One the run has emptied
    /// already is dropped from `later` when it is another file, or missing:
    /// the front end deletes a volume once it is emptied.
    pub(crate) fn check_later(
        &self,
        later: &mut [Option<fs::File>],
        journal: &Journal,
    ) -> Result<()> {
        if later.len() != self.later.len() || journal.parts.len() != later.len() + 1 {
            bail!(
                "the volumes handed over are not the ones {} was split into. Nothing was \
                 modified",
                paths_name(journal)
            );
        }
        let unchanged = if journal.keep {
            u64::MAX
        } else if journal.done {
            0
        } else {
            journal_unchanged(journal)
        };
        let mut start = journal.parts[0].1;
        for (i, (slot, recorded)) in later.iter_mut().zip(&self.later).enumerate() {
            let (name, original) = &journal.parts[i + 1];
            let needed = if journal.keep {
                *original
            } else if journal.done {
                0
            } else {
                journal.committed_len.saturating_sub(start).min(*original)
            };
            let stable = unchanged.saturating_sub(start).min(*original);
            // An interrupted restore may have written over the bytes the
            // binding covers, as `read_original` allows for in the first.
            let binding = recorded.binding.clone();
            if let Some(undo) = &journal.restoring {
                binding.note_overwritten(start, *original, undo);
            }
            start += original;
            let matches = |file: &fs::File| -> io::Result<Option<String>> {
                let id = crate::platform::file_identity(file)?;
                if id.file != recorded.file {
                    return Ok(Some(format!(
                        "its file number is {}, not {}",
                        id.file, recorded.file
                    )));
                }
                if crate::platform::file_link_count(file)? != 1 {
                    return Ok(Some("it has another hard link".into()));
                }
                let len = file.metadata()?.len();
                if len < needed || len > *original {
                    return Ok(Some(format!(
                        "its length is {len} bytes, not between {needed} and {original} bytes"
                    )));
                }
                // One the run emptied already has nothing left to compare,
                // and is known by its identity, as on the desktop.
                let emptied = needed == 0 && recorded.binding.emptied(file)?;
                if !emptied && !binding.matches(file, stable)? {
                    return Ok(Some(
                        "its first bytes are not the ones the extraction began with".into(),
                    ));
                }
                Ok(None)
            };
            let why = match slot.as_ref() {
                Some(file) => {
                    matches(file).with_context(|| format!("reading {}", name.display()))?
                }
                None => Some("it is missing".into()),
            };
            match why {
                None => {}
                // Nothing is left to extract from it: a file there now is
                // not the run's, and is left alone.
                Some(_) if needed == 0 && (journal.merge_input.is_none() || slot.is_none()) => {
                    *slot = None
                }
                Some(_) if slot.is_none() => {
                    return Err(crate::archive::MissingVolume::new(name.clone()).into());
                }
                Some(why) => bail!(
                    "{} is not the volume this extraction began on: {why}. Put the original \
                     volume back to continue, or discard the extraction. Nothing was modified",
                    name.display()
                ),
            }
        }
        Ok(())
    }
}

/// The bytes of the joined archive nothing has changed yet in a run that
/// cuts it: below the cut, and below the unit whose bytes are freed as it
/// streams.
fn journal_unchanged(journal: &Journal) -> u64 {
    let mut n = journal.committed_len;
    if let Some(r) = &journal.resume {
        n = n.min(r.unit);
    }
    n
}

/// Reads `len` bytes of `file` at `at` as the run left them: bytes an
/// interrupted restore wrote over come back first.
fn read_original(file: &fs::File, at: u64, len: u64, journal: &Journal) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; len as usize];
    crate::platform::read_exact_at(file, &mut bytes, at)?;
    for (from, saved) in journal.restoring.iter().flatten() {
        let (from, to) = (*from, from + saved.len() as u64);
        let (lo, hi) = (from.max(at), to.min(at + len));
        if lo < hi {
            bytes[(lo - at) as usize..(hi - at) as usize]
                .copy_from_slice(&saved[(lo - from) as usize..(hi - from) as usize]);
        }
    }
    Ok(bytes)
}

fn paths_name(journal: &Journal) -> String {
    journal.parts[0].0.display().to_string()
}

impl Paths {
    /// Locks the folder of a held run's progress files ([`Paths::held`]),
    /// through a `lock` file in it, for as long as what this returns lives.
    /// A run on them and a discard of them each take it, so neither works
    /// on progress files the other is using.
    pub(crate) fn lock_run(&self) -> Result<crate::platform::Exclusive> {
        let identity = self
            .identity
            .as_ref()
            .context("an archive handed over open needs Paths::held")?;
        let at = identity.with_file_name("lock");
        if let Some(dir) = at.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&at)
            .with_context(|| format!("opening {}", at.display()))?;
        crate::platform::hold_exclusive(file).map_err(|e| match e.kind() {
            io::ErrorKind::WouldBlock => anyhow!(
                "the progress in {} is in use by another HatchZip run",
                at.parent().unwrap_or(Path::new(".")).display()
            ),
            _ => anyhow::Error::from(e).context(format!("locking {}", at.display())),
        })
    }
}

/// Removes one progress file, taking its absence as already done.
fn remove_one(p: &Path) -> Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", p.display()))
        }
        _ => Ok(()),
    }
}

pub struct Plan {
    pub(crate) rar_initial: Option<crate::archive::rar_volumes::Volumes>,
    pub(crate) discard_backups: std::collections::BTreeMap<PathBuf, crate::platform::Identity>,
    pub format: &'static str,
    pub tail_start: u64,
    pub output: PathBuf,
    pub total_size: u64,
    pub keep: bool,
    /// Existing files are moved aside before the first entry is extracted,
    /// and what to do with each once it completes.
    pub replace: Option<Replace>,
    pub case_folders: Vec<PathBuf>,
    pub case_beyond_ascii: bool,
    /// Folder entries with a mode or a time, saved before anything is
    /// extracted.
    pub folders: Vec<crate::folders::Folder>,
    /// The selected entries, if not every one is extracted.
    pub only: Option<Vec<PathBuf>>,
    /// See [`Journal::shared`].
    pub shared: bool,
    /// What the archive's names that are not UTF-8 were read as, if it
    /// has any.
    pub names: Option<NameEncoding>,
    /// See [`Journal::names_explicit`].
    pub names_explicit: bool,
    /// See [`Journal::leave_archive`].
    pub leave_archive: bool,
    /// See [`Journal::renamed`].
    pub renamed: Vec<(PathBuf, String)>,
    /// See [`Journal::rename_trailing`].
    pub rename_trailing: bool,
    /// See [`Journal::made`].
    pub made: Vec<PathBuf>,
    pub(crate) fixed_zip64: bool,
}

/// Whether reading names as `names` needs [`NAMES_VERSION`] or
/// [`EXPLICIT_NAMES_VERSION`]: CP437 is what builds before it read them as
/// unless an explicit `--name-encoding` also decoded valid-UTF-8 bytes.
fn names_to_record(names: Option<NameEncoding>, explicit: bool) -> Option<NameEncoding> {
    if explicit {
        names
    } else {
        names.filter(|&n| n != NameEncoding::Cp437)
    }
}

fn version_for(
    keep: bool,
    replace: Option<&Replace>,
    case_folders: &[PathBuf],
    folders: bool,
    only: bool,
    skip_damaged: bool,
    shared: bool,
) -> u32 {
    if shared {
        SHARED_VERSION
    } else if skip_damaged {
        DAMAGED_VERSION
    } else if only {
        SELECT_VERSION
    } else if folders {
        FOLDERS_VERSION
    } else if !case_folders.is_empty() {
        CASE_VERSION
    } else if replace.is_some_and(Replace::chose) {
        CHOOSE_VERSION
    } else if replace.is_some() {
        REPLACE_VERSION
    } else if keep {
        KEEP_VERSION
    } else {
        VERSION
    }
}

impl Journal {
    // Save both sides of the cut in the same atomic write as the new length.
    // A crash may leave the archive either side of that truncation.
    pub(crate) fn note_input(&mut self, paths: &Paths, storage: &Storage) -> Result<()> {
        if storage.is_held() && !self.keep {
            return HeldIdentity::note(paths, storage, self);
        }
        if let Some(id) = &mut self.merge_input {
            let cut = self.committed_len;
            let first = self.parts[0].1;
            id.near = id.sample(storage, near_range(false, first, cut, self.resume.as_ref()))?;
            let end = storage
                .first_len()?
                .min(first)
                .min(cut.saturating_add(NEAR));
            id.above = id.sample(storage, (cut < end).then_some((cut, end)))?;
        }
        Ok(())
    }

    /// Even after the last commit the name may hold a different archive.
    /// Check before resuming output work as well as before removing the input.
    pub(crate) fn check_merge_input(&self) -> Result<()> {
        if self.keep || !self.replace.as_ref().is_some_and(|r| r.merge) {
            return Ok(());
        }
        let id = self.merge_input.as_ref().context(
            "missing archive identity in the merge journal. Keep the archive and its progress files together. Nothing was modified"
        )?;
        let parts = self.active_parts();
        let open = |path: &Path| -> Result<Option<fs::File>> {
            match crate::platform::open_read_no_follow(path) {
                Ok(file) => Ok(Some(file)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e).with_context(|| format!("checking {}", path.display())),
            }
        };
        if let Some(file) = open(&parts[0].0)? {
            id.check(&file, self)?;
        }
        let mut later = parts
            .iter()
            .skip(1)
            .map(|(p, _)| open(p))
            .collect::<Result<Vec<_>>>()?;
        id.check_later(&mut later, self)
    }

    pub(crate) fn selected_volumes(&self) -> bool {
        matches!(
            self.version,
            SELECTED_KEEP_VERSION | SELECTED_IN_PLACE_VERSION
        )
    }

    pub(crate) fn volume_bindings(&self) -> Result<Option<Vec<VolumeBinding>>> {
        if self.version != SELECTED_IN_PLACE_VERSION {
            return Ok(None);
        }
        crate::chosen::volume_bindings(&self.active_parts()[0].0, &self.output, &self.parts)
            .map(Some)
            .context("HatchZip could not confirm the original selected volumes")
    }

    /// The archive's storage for a run that goes on with this journal:
    /// opened by its recorded paths, or for an archive handed over open
    /// through [`Self::held`]. A held one opened for writing is checked
    /// again once the run holds it locked, and only then may it be changed:
    /// until the lock, another run may have been cutting it, and may have
    /// moved its journal on.
    pub(crate) fn reopen_storage(&self, writable: bool) -> Result<Storage> {
        match &self.held {
            Some(held) => {
                let mut later = held
                    .later
                    .iter()
                    .map(|f| f.as_ref().map(fs::File::try_clone).transpose())
                    .collect::<io::Result<Vec<_>>>()
                    .with_context(|| format!("opening {}", self.parts[0].0.display()))?;
                // Volumes that are not the run's any more are left out
                // before the storage holds them.
                held.identity.check_later(&mut later, self)?;
                let kept: Vec<bool> = later.iter().map(Option::is_some).collect();
                let storage = Storage::reopen_held(&held.file, &self.parts, later, writable)?;
                if writable {
                    self.check_unchanged(held)?;
                    held.identity.check(&held.file, self)?;
                    let mut again = storage.held_later()?;
                    held.identity.check_later(&mut again, self)?;
                    if again.iter().map(Option::is_some).collect::<Vec<_>>() != kept {
                        bail!(
                            "the volumes of {} changed while they were being opened. Nothing \
                             was modified",
                            self.parts[0].0.display()
                        );
                    }
                    storage.release_held();
                }
                Ok(storage)
            }
            None if self.held_run => bail!(
                "the extraction of {} was handed its archive open, and only goes on with the \
                 file it is handed again. Nothing was modified",
                self.parts[0].0.display()
            ),
            None => {
                self.check_merge_input()?;
                Storage::from_parts(self.active_parts(), writable)
            }
        }
    }

    /// Reads the journal and the identity record again and refuses if
    /// either says something else than what this run loaded.
    fn check_unchanged(&self, held: &Held) -> Result<()> {
        let changed = || {
            anyhow!(
                "the progress of {} changed while it was being opened, so another run may be \
                 working on it. Nothing was modified",
                self.parts[0].0.display()
            )
        };
        let on_disk: Self = fs::read(&held.journal_at)
            .map_err(anyhow::Error::from)
            .and_then(|b| Ok(serde_json::from_slice(&b)?))
            .map_err(|_| changed())?;
        let same = on_disk.committed_len == self.committed_len
            && on_disk.done == self.done
            && on_disk.resume == self.resume
            && on_disk.restoring == self.restoring
            && on_disk.keep == self.keep
            && on_disk.parts == self.parts
            && on_disk.tail_start == self.tail_start
            && on_disk.tail_crc == self.tail_crc;
        let identity: Option<HeldIdentity> = fs::read(&held.identity_at)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        if !same || identity.as_ref() != Some(&held.identity) {
            return Err(changed());
        }
        Ok(())
    }

    /// Whether the archive is still there to work on. One handed over open
    /// is, through its handle.
    /// For a split set handed over open, the volumes after the first that
    /// are empty now, by index in the set and file number. Only volumes the
    /// identity check accepted as the run's are held, so a run finished
    /// after its last commit (`engine::finish_orphaned`) offers these for
    /// the front end to delete, as a run going on offers
    /// [`Storage::emptied_volumes`].
    pub fn emptied_held_volumes(&self) -> Vec<(usize, u64)> {
        let later = self.held.iter().flat_map(|h| h.later.iter().enumerate());
        later
            .filter_map(|(i, f)| {
                let m = f.as_ref()?.metadata().ok()?;
                let inode = crate::platform::file_identity(f.as_ref()?).ok()?.file;
                (m.len() == 0).then_some((i + 1, inode))
            })
            .collect()
    }

    pub(crate) fn archive_present(&self) -> bool {
        self.held.is_some() || self.active_parts()[0].0.exists()
    }

    pub(crate) fn active_parts(&self) -> &[(PathBuf, u64)] {
        if self.volume_locations.is_empty() {
            &self.parts
        } else {
            &self.volume_locations
        }
    }

    pub(crate) fn kept_volume_samples(&self) -> Result<Vec<[u8; 32]>> {
        crate::chosen::kept_volume_samples(&self.active_parts()[0].0, &self.output, &self.parts)
            .context("HatchZip could not confirm the original kept volumes")
    }

    pub(crate) fn can_locate_volumes(&self) -> bool {
        self.selected_volumes() && !self.done && self.restoring.is_none()
    }

    fn read_volume_locations(&mut self, archive: &Path) -> Result<()> {
        if !self.selected_volumes() {
            return Ok(());
        }
        let replacements = crate::chosen::volume_replacements(archive, &self.output, &self.parts)
            .context("HatchZip could not confirm the selected volume locations")?;
        if !replacements.is_empty() || self.parts[0].0 != archive {
            let mut parts = self.parts.clone();
            // Keep the record's original spelling in the journal. Recovery
            // uses the path the user opened, as with other archive formats.
            let original_parent = self.parts[0].0.parent();
            if let Some(parent) = archive.parent()
                && original_parent != Some(parent)
            {
                for (path, _) in &mut parts[1..] {
                    if path.parent() == original_parent
                        && let Some(name) = path.file_name()
                    {
                        *path = parent.join(name);
                    }
                }
            }
            parts[0].0 = archive.to_path_buf();
            for (index, path) in replacements {
                let (old, _) = parts
                    .get_mut(index)
                    .filter(|_| index > 0)
                    .context("A saved volume location is out of range")?;
                if !path.is_absolute() || path.file_name() != old.file_name() {
                    bail!("A saved volume location has the wrong name");
                }
                *old = path;
            }
            self.volume_locations = parts;
        }
        Ok(())
    }

    pub(crate) fn chosen_volumes(&self, archive: &Path) -> bool {
        if self.keep {
            crate::chosen::chose_volume_parts(archive, &self.output, &self.parts)
        } else {
            crate::chosen::volume_bindings(archive, &self.output, &self.parts).is_some()
        }
    }

    pub fn create(paths: &Paths, storage: &Storage, plan: Plan) -> Result<Self> {
        let parts = storage.record();
        let names = names_to_record(plan.names, plan.names_explicit);
        let names_explicit = plan.names_explicit && names.is_some();
        // A kept archive is never emptied and a pack's restore deletes its
        // own. A front end that deletes the archive holds one file, so a set
        // of volumes is never left to it.
        if plan.leave_archive && (plan.keep || plan.shared || parts.len() > 1 || names_explicit) {
            bail!(
                "only a whole archive in one file, extracted in place without explicit name \
                 decoding, can be left for the caller to delete. Nothing was modified"
            );
        }
        let version = if storage.selected_volumes() {
            let chosen = if plan.keep {
                crate::chosen::chose_volume_parts(&paths.archive, &plan.output, &parts)
            } else {
                storage.volume_bindings().is_some_and(|ids| {
                    crate::chosen::volume_bindings(&paths.archive, &plan.output, &parts).as_deref()
                        == Some(ids)
                })
            };
            // RAR keeps its index in every volume's headers and saves no
            // tail; the other formats save theirs as any extraction does.
            let rar = plan.format == crate::archive::RAR;
            // Names read as a code page or renamed entries need a version of
            // their own too.
            if names.is_some() {
                bail!(
                    "this ZIP's names are not UTF-8, and an archive whose parts are in several \
                     folders is only extracted with names that are. Put every part next to the \
                     first one and try again. Nothing was modified"
                );
            }
            if !plan.renamed.is_empty() {
                bail!(
                    "entries whose names are changed cannot be extracted from an archive whose \
                     parts are in several folders. Put every part next to the first one and try \
                     again. Nothing was modified"
                );
            }
            if plan.fixed_zip64 {
                bail!(
                    "this split ZIP uses non-standard ZIP64 headers and cannot be extracted while \
                     its parts are in several folders. Put every part next to the first one and \
                     try again. Nothing was modified"
                );
            }
            if plan.shared
                || plan.replace.as_ref().is_some_and(|r| r.merge)
                || (rar && plan.tail_start != storage.original_len())
                || !paths.beside_archive()
                || !fsutil::same_path(&paths.archive, storage.primary())
                || !chosen
            {
                bail!(
                    "HatchZip cannot start an extraction with these selected volumes. Nothing was modified"
                );
            }
            if plan.keep {
                SELECTED_KEEP_VERSION
            } else {
                SELECTED_IN_PLACE_VERSION
            }
        } else if plan.fixed_zip64 && plan.format == crate::archive::SPLIT_ZIP {
            FIXED_ZIP64_VERSION
        } else if !plan.renamed.is_empty() {
            RENAMED_VERSION
        } else if names_explicit {
            EXPLICIT_NAMES_VERSION
        } else if names.is_some() {
            NAMES_VERSION
        } else {
            version_for(
                plan.keep,
                plan.replace.as_ref(),
                &plan.case_folders,
                !plan.folders.is_empty(),
                plan.only.is_some(),
                false,
                plan.shared,
            )
        };
        // Before the journal, so no older build ever finds the journal of a
        // run on a split ZIP without the stub next to its `.zip`.
        if plan.format == crate::archive::SPLIT_ZIP {
            paths.write_stub()?;
        }
        let mut tail = Vec::new();
        let mut r = storage.reader(None);
        r.seek(SeekFrom::Start(plan.tail_start))?;
        r.read_to_end(&mut tail)?;
        fsutil::write_atomic(&paths.tail, &tail)?;
        let folders = crate::folders::save(&paths.folders, &plan.folders)?;
        let journal = Self {
            watch_id: storage.reads().watch.as_ref().map(|w| w.id.clone()),
            version,
            format: plan.format.to_string(),
            parts,
            volume_locations: Vec::new(),
            tail_start: plan.tail_start,
            tail_crc: crc32fast::hash(&tail),
            output: plan.output,
            total_size: plan.total_size,
            committed_len: storage.original_len(),
            links: Vec::new(),
            links_retired_before_settle: true,
            discard_backups: plan.discard_backups,
            skip_outputs: Default::default(),
            resume: None,
            done: false,
            restoring: None,
            keep: plan.keep,
            merge_input: if plan.replace.as_ref().is_some_and(|r| r.merge) && !plan.keep {
                Some(HeldIdentity::capture_merge(storage)?)
            } else {
                None
            },
            replace: plan.replace,
            owned: Default::default(),
            staging: Default::default(),
            link_stages: Default::default(),
            skipped_references: Default::default(),
            settling: Default::default(),
            case_folders: plan.case_folders,
            case_beyond_ascii: plan.case_beyond_ascii,
            folders,
            folders_left: false,
            fixed_zip64: plan.fixed_zip64 && plan.format == crate::archive::SPLIT_ZIP,
            only: plan.only,
            shared: plan.shared,
            skip_damaged: false,
            damaged: Vec::new(),
            names,
            names_explicit,
            held: None,
            held_run: paths.identity.is_some(),
            leave_archive: plan.leave_archive,
            emptied: false,
            rar_initial: plan.rar_initial,
            volumes_out: None,
            renamed: plan.renamed,
            rename_trailing: plan.rename_trailing,
            made: plan.made,
        };
        journal.save(paths)?;
        Ok(journal)
    }

    /// For a resume, before it changes anything: the list is read at the very
    /// end, and a resume past a missing or damaged one would free the rest of
    /// the archive and only then fail. Nothing else needs the list, so a lost
    /// one stops neither a look at the archive nor a restore.
    pub fn check_folders(&self, paths: &Paths) -> Result<()> {
        if let Some(saved) = self.folders {
            crate::folders::load(&paths.folders, saved).map_err(|e| {
                anyhow!("{e:#}. Put it back, or run `hatchzip restore` to give the archive back.")
            })?;
        }
        Ok(())
    }

    pub fn load(paths: &Paths) -> Result<(Self, Arc<Tail>)> {
        let bytes = fs::read(&paths.journal)
            .with_context(|| format!("reading {}", paths.journal.display()))?;
        // The version is checked before the rest is parsed, so a newer layout
        // gets the version message rather than a confusing parse error.
        #[derive(Deserialize)]
        struct Versioned {
            version: u32,
            base_version: Option<u32>,
            pending_base_version: Option<u32>,
            rar_base_version: Option<u32>,
        }
        let header = serde_json::from_slice::<Versioned>(&bytes)
            .with_context(|| format!("{} is damaged", paths.journal.display()))?;
        let version = header.version;
        if version == STUB_VERSION {
            bail!(
                "{} marks {} as the last part of a split ZIP being extracted from its .z01 part. \
                 Open the .z01 part to continue that extraction, or delete {} if no extraction \
                 of it is in progress. Nothing was modified",
                paths.journal.display(),
                paths.archive.display(),
                paths.journal.display()
            );
        }
        let has_fixed_zip64 = version == FIXED_ZIP64_VERSION
            && serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|v| v.get("fixed_zip64")?.as_bool())
                == Some(true);
        if !READABLE.contains(&version) && !has_fixed_zip64 {
            let which = if version > VERSION {
                "a newer"
            } else {
                "an older"
            };
            bail!(
                "{} was written by {which} HatchZip version (journal format {version}); \
                 complete the extraction with that version",
                paths.journal.display()
            );
        }
        let mut journal: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("{} is damaged", paths.journal.display()))?;
        journal.held_run = paths.identity.is_some();
        // Preview builds wrote solid RAR records before these numbers were
        // assigned to renamed files, merges and pending targets.
        let rar = journal.rar_version();
        let preview = rar && journal.rar_initial.is_none();
        let version = match version {
            20 if preview && !journal.leave_archive => RAR_POINT_VERSION,
            21 if preview && journal.leave_archive => LEAVE_RAR_VERSION,
            21 if preview && !journal.replace.as_ref().is_some_and(|r| r.merge) => {
                RAR_POINT_VERSION
            }
            22 if preview && journal.leave_archive && header.pending_base_version.is_none() => {
                LEAVE_RAR_VERSION
            }
            v => v,
        };
        if rar != matches!(version, RAR_POINT_VERSION | LEAVE_RAR_VERSION)
            || (rar
                && (!journal.rar_fits() || journal.leave_archive != (version == LEAVE_RAR_VERSION)))
            || (!rar && header.rar_base_version.is_some())
        {
            bail!("{} is damaged", paths.journal.display());
        }
        if rar {
            journal.version = match header.rar_base_version {
                Some(v) if READABLE.contains(&v) && v < RAR_POINT_VERSION => v,
                Some(_) => bail!("{} is damaged", paths.journal.display()),
                None if journal.leave_archive => LEAVE_ARCHIVE_VERSION,
                None => journal.version_now(),
            };
        }
        if !journal.skip_outputs.is_empty() {
            let keep: std::collections::HashSet<_> = journal
                .replace
                .iter()
                .filter(|r| !r.merge && !journal.shared)
                .flat_map(|r| &r.keep)
                .collect();
            if journal.version != SKIP_OUTPUTS_VERSION
                || !journal.skip_outputs.keys().all(|p| keep.contains(p))
            {
                bail!("{} is damaged", paths.journal.display());
            }
        }
        // Unwrap the version before validating any settings.
        // Only the underlying version distinguishes picked volumes from
        // siblings. For early reference journals use the saved volume
        // choices if they match this archive and output.
        if journal.version == SKIP_OUTPUTS_VERSION {
            // This reader also understands pending links and RAR references.
            journal.version = header
                .base_version
                .filter(|v| READABLE.contains(v) && *v < PENDING_TARGETS_VERSION)
                .filter(|_| !journal.skip_outputs.is_empty())
                .with_context(|| format!("{} is damaged", paths.journal.display()))?;
        } else if journal.version == RAR_REFERENCE_VERSION {
            if !journal.needs_reference_reader() {
                bail!("{} is damaged", paths.journal.display());
            }
            journal.version = match header.base_version {
                Some(v) if READABLE.contains(&v) && v < RAR_REFERENCE_VERSION => v,
                Some(_) => bail!("{} is damaged", paths.journal.display()),
                None if journal.chosen_volumes(&paths.archive) => {
                    if journal.keep {
                        SELECTED_KEEP_VERSION
                    } else {
                        SELECTED_IN_PLACE_VERSION
                    }
                }
                None => {
                    journal.version = journal.version_now();
                    journal.disk_version()
                }
            };
        } else if header.base_version.is_some() {
            bail!("{} is damaged", paths.journal.display());
        }
        // Unwrap the temporary version before checking the normal format,
        // including selected volumes and archives left to the front end.
        if journal.version == PENDING_TARGETS_VERSION {
            let base = header
                .pending_base_version
                .filter(|v| READABLE.contains(v) && *v < PENDING_TARGETS_VERSION)
                .filter(|_| journal.pending_targets())
                .with_context(|| format!("{} is damaged", paths.journal.display()))?;
            journal.version = base;
        }
        // The 7z point version says nothing about the other fields, which
        // are checked against the version they would be written as without
        // the point.
        // Nor does the version of a run left to its front end, or a renamed
        // run (version 20 is newer than both 15 and 17, so builds that read
        // it know both resume points too).
        let version = journal.version;
        let leaves = version == LEAVE_ARCHIVE_VERSION || version == LEAVE_INSIDE_VERSION;
        let merge = version == MERGE_VERSION;
        if merge != journal.replace.as_ref().is_some_and(|r| r.merge)
            || (merge
                && (journal.shared
                    || journal
                        .replace
                        .as_ref()
                        .is_some_and(|r| !r.keep.is_empty() || (!r.moved && r.both.is_empty()))))
        {
            bail!("{} is damaged", paths.journal.display());
        }
        let supports_points = version == RENAMED_VERSION || merge;
        let sevenz_point = journal.sevenz_point();
        if sevenz_point
            != (version == SEVENZ_POINT_VERSION || ((leaves || supports_points) && sevenz_point))
            || (sevenz_point && journal.format != "7z")
        {
            bail!("{} is damaged", paths.journal.display());
        }
        // The same for a point inside an xz block or a zstd frame, which
        // only a .tar.xz, a .tar.zst or a .xz or .zst holding one file makes:
        // version 17, 18 for a run left to its front end, or 20 for a renamed
        // run. Never 16, which 0.2.0 reads.
        let inside_point = journal.inside_point();
        if inside_point
            != (version == INSIDE_POINT_VERSION
                || version == LEAVE_INSIDE_VERSION
                || (supports_points && inside_point))
            || (inside_point
                && !matches!(journal.format.as_str(), "tar.xz" | "xz" | "tar.zst" | "zst"))
        {
            bail!("{} is damaged", paths.journal.display());
        }
        if journal.inside().is_some() {
            journal.locate_state(paths)?;
        }
        // Only a run left to its front end is emptied, and only once every
        // entry is out.
        if journal.leave_archive != leaves
            || (journal.emptied && (!leaves || !journal.done || sevenz_point))
            || (leaves
                && (journal.keep
                    || journal.shared
                    || journal.parts.len() > 1
                    || journal.names_explicit))
        {
            bail!("{} is damaged", paths.journal.display());
        }
        let version = if sevenz_point || inside_point || leaves || merge {
            journal.version_now()
        } else {
            version
        };
        // A selection always keeps the archive. Damaged extraction, shared
        // pack restore and picked RAR volumes use separate journal versions.
        let case = version == CASE_VERSION;
        let folders = version == FOLDERS_VERSION;
        let selects = version == SELECT_VERSION;
        let skips = version == DAMAGED_VERSION;
        // The shared version is written whatever else the run does too, and
        // never keeps the archive, selects or saves damaged entries: only a
        // pack's restore writes it.
        let shares = version == SHARED_VERSION;
        let selected_volumes = journal.selected_volumes();
        // Written whatever else the run does, like the shared version, so
        // the version says nothing about the rest; the fields do.
        let names = version == NAMES_VERSION;
        let explicit_names = version == EXPLICIT_NAMES_VERSION;
        let renamed_v = version == RENAMED_VERSION;
        let fixed_zip64_v = version == FIXED_ZIP64_VERSION;
        let top_v = renamed_v || fixed_zip64_v;
        let any_names = names || explicit_names;
        let later = folders || selects || skips || shares || selected_volumes || any_names || top_v;
        let replaces = version == REPLACE_VERSION || version == CHOOSE_VERSION;
        let inside = |p: &PathBuf| {
            p.components().next().is_some()
                && p.components().all(|c| matches!(c, Component::Normal(_)))
        };
        if (!selects
            && !skips
            && !shares
            && !selected_volumes
            && !any_names
            && !top_v
            && journal.folders.is_some() != folders)
            || (!any_names && !top_v && journal.shared != shares)
            || (journal.shared && journal.keep)
            || (journal.folders_left && journal.folders.is_none())
            || (!skips
                && !selected_volumes
                && !any_names
                && !top_v
                && journal.only.is_some() != selects)
            || ((journal.only.is_some() || selects || version == SELECTED_KEEP_VERSION)
                && !journal.keep)
            || (version == SELECTED_IN_PLACE_VERSION && journal.keep)
            || (!any_names && !top_v && journal.skip_damaged != skips)
            || (journal.skip_damaged && journal.replace.is_some())
            || (!journal.skip_damaged && !journal.damaged.is_empty())
            || (!top_v && journal.names.is_some() != any_names)
            || (!top_v && journal.names_explicit != explicit_names)
            || (journal.names_explicit && journal.names.is_none())
            || (journal.names == Some(NameEncoding::Cp437) && !journal.names_explicit)
            || (journal.names.is_some()
                && !matches!(journal.format.as_str(), "zip" | crate::archive::SPLIT_ZIP))
            || (renamed_v && journal.renamed.is_empty())
            || (selected_volumes && (!journal.renamed.is_empty() || journal.fixed_zip64))
            || (!fixed_zip64_v && journal.fixed_zip64)
            || (journal.fixed_zip64 && journal.format != crate::archive::SPLIT_ZIP)
            || !journal
                .damaged
                .iter()
                .all(|d| inside(&d.path) && d.saved <= d.size && d.reread_from <= d.saved)
            || journal.only.as_ref().is_some_and(|o| {
                o.is_empty()
                    || !o.iter().all(|p| {
                        p.components().next().is_some()
                            && p.components().all(|c| matches!(c, Component::Normal(_)))
                    })
            })
            || (case && journal.case_folders.is_empty())
            || (!case && !later && !journal.case_folders.is_empty())
            || (journal.case_beyond_ascii && journal.case_folders.is_empty())
            || (!case
                && !later
                && (journal.replace.is_some() != replaces
                    || journal.replace.as_ref().is_some_and(Replace::chose)
                        != (version == CHOOSE_VERSION)
                    || (!replaces && journal.keep != (version == KEEP_VERSION))))
            // The top of the output, where names can meet, is an empty path.
            || journal
                .case_folders
                .iter()
                .any(|p| !p.components().all(|c| matches!(c, Component::Normal(_))))
        {
            bail!("{} is damaged", paths.journal.display());
        }
        // Each is joined to the output folder and renamed, so each must stay
        // inside it.
        if let Some(r) = &journal.replace
            && !r
                .keep
                .iter()
                .chain(&r.both)
                .chain(journal.discard_backups.keys())
                .all(inside)
        {
            bail!("{} is damaged", paths.journal.display());
        }
        if !selected_volumes {
            journal.version = journal.version_now();
        }
        journal.check_bound(paths)?;
        journal.read_volume_locations(&paths.archive)?;
        // A file past what a saved index can hold is not one HatchZip
        // wrote, and reading it whole would take the memory before any
        // check could run: journals are read before their owner is.
        let tail_size = fs::metadata(&paths.tail)
            .with_context(|| format!("reading {}", paths.tail.display()))?
            .len();
        if tail_size > crate::engine::max_tail() {
            bail!(
                "{} is larger than any saved index HatchZip writes, so it does not belong to \
                 {}. Nothing was modified",
                paths.tail.display(),
                paths.archive.display()
            );
        }
        let tail =
            fs::read(&paths.tail).with_context(|| format!("reading {}", paths.tail.display()))?;
        let len = journal
            .parts
            .iter()
            .try_fold(0u64, |sum, (_, l)| sum.checked_add(*l))
            .ok_or_else(|| anyhow!("{} is damaged", paths.journal.display()))?;
        if crc32fast::hash(&tail) != journal.tail_crc
            || journal.tail_start.checked_add(tail.len() as u64) != Some(len)
        {
            bail!("{} does not match its journal", paths.tail.display());
        }
        let tail = Arc::new(Tail {
            start: journal.tail_start,
            bytes: tail,
        });
        Ok((journal, tail))
    }

    fn pending_targets(&self) -> bool {
        self.done
            && self.links_retired_before_settle
            && !self.owned.is_empty()
            && !self.shared
            && self.replace.as_ref().is_some_and(|r| !r.merge && r.chose())
    }

    fn needs_reference_reader(&self) -> bool {
        !self.skipped_references.is_empty()
            || self
                .links
                .iter()
                .any(|link| link.kind == LinkKind::Copy || link.target_hash.is_some())
    }

    fn disk_version(&self) -> u32 {
        // Selected volumes keep their own version: it records where the
        // volumes are. Such a run never streams, and a load refuses a 7z
        // point in any version but 15, so the two never meet in a journal
        // that loads.
        if self.replace.as_ref().is_some_and(|r| r.merge) {
            MERGE_VERSION
        } else if self.leave_archive && self.inside_point() {
            LEAVE_INSIDE_VERSION
        } else if self.leave_archive {
            LEAVE_ARCHIVE_VERSION
        } else if !self.renamed.is_empty() && !self.selected_volumes() {
            // Version 20 is newer than both 15 and 17, so a renamed run with
            // a 7z or inside resume point stays at 20 rather than dropping
            // back to a version older builds could read without `renamed`.
            RENAMED_VERSION
        } else if self.sevenz_point() && !self.selected_volumes() {
            SEVENZ_POINT_VERSION
        } else if self.inside_point() && !self.selected_volumes() {
            INSIDE_POINT_VERSION
        } else {
            self.version
        }
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        let mut version = self.disk_version();
        let skip = !self.skip_outputs.is_empty();
        let pending = self.pending_targets();
        let references = self.needs_reference_reader();
        if !self.rar_version() && !skip && !pending && !references && version == self.version {
            return fsutil::write_atomic(&paths.journal, &serde_json::to_vec(self)?);
        }
        let mut value = serde_json::to_value(self)?;
        if skip {
            value["base_version"] = version.into();
            version = SKIP_OUTPUTS_VERSION;
        } else {
            if pending {
                value["pending_base_version"] = version.into();
                version = PENDING_TARGETS_VERSION;
            }
            if references {
                value["base_version"] = version.into();
                version = RAR_REFERENCE_VERSION;
            }
        }
        if self.rar_version() {
            value["rar_base_version"] = version.into();
            version = if self.leave_archive {
                LEAVE_RAR_VERSION
            } else {
                RAR_POINT_VERSION
            };
        }
        value["version"] = version.into();
        fsutil::write_atomic(&paths.journal, &serde_json::to_vec(&value)?)
    }

    /// Whether the resume point is inside a 7z block: see
    /// [`SEVENZ_POINT_VERSION`].
    fn sevenz_point(&self) -> bool {
        self.resume
            .as_ref()
            .and_then(|r| r.stream.as_deref())
            .is_some_and(|s| s.kind == crate::archive::targz::CodecKind::SevenZ)
    }

    /// Whether the resume point is inside an xz block or a zstd frame: see
    /// [`INSIDE_POINT_VERSION`].
    pub(crate) fn inside_point(&self) -> bool {
        self.inside().is_some() && self.rar_point().is_none()
    }

    /// The volumes of the solid RAR the resume point is in, if it is in one.
    pub(crate) fn rar_point(&self) -> Option<&crate::archive::rar_volumes::Volumes> {
        self.resume
            .as_ref()
            .and_then(|r| r.stream.as_deref())
            .and_then(|s| s.rar.as_ref())
    }

    /// The recorded checksums and the exact prefix they cover.
    pub(crate) fn rar_checkpoint(&self) -> Option<(&crate::archive::rar_volumes::Volumes, u64)> {
        Some((self.rar_point()?, self.resume.as_ref()?.bit / 8))
    }

    /// How many volumes at the front of a solid RAR set lie wholly before
    /// the resume point, so that nothing in them is needed any more.
    pub(crate) fn volumes_spent(&self) -> usize {
        let at = match &self.resume {
            Some(r) if self.rar_point().is_some() => r.bit / 8,
            _ => return 0,
        };
        let mut end = 0u64;
        let spent = self.parts.iter().take_while(|(_, len)| {
            end = end.saturating_add(*len);
            end <= at
        });
        spent.count()
    }

    /// Whether this is written as [`RAR_POINT_VERSION`] or
    /// [`LEAVE_RAR_VERSION`].
    fn rar_version(&self) -> bool {
        self.rar_initial.is_some() || self.rar_point().is_some() || self.volumes_out.is_some()
    }

    /// Exactly one set of volume records belongs to each stage of a solid RAR run.
    fn rar_fits(&self) -> bool {
        let point = self.resume.as_ref().and_then(|r| r.stream.as_deref());
        let volumes = match (&self.rar_initial, self.rar_point(), &self.volumes_out) {
            (Some(v), None, None)
                if !self.done
                    && self.resume.is_none()
                    && v.0
                        .iter()
                        .all(|p| p.ends.is_empty() && p.headers_sha256.len() == 32) =>
            {
                v
            }
            (None, Some(v), None) if !self.done => v,
            (None, None, Some(v)) if self.done && point.is_none() => v,
            _ => return false,
        };
        self.format == crate::archive::RAR
            && !self.keep
            && volumes.fits(&self.parts)
            && point.is_none_or(|s| s.kind == crate::archive::targz::CodecKind::Rar)
    }

    fn inside(&self) -> Option<&crate::archive::targz::Inside> {
        self.resume
            .as_ref()
            .and_then(|r| r.stream.as_deref())
            .and_then(|s| s.inside.as_ref())
    }

    /// Notes which snapshot file holds the decoder state the resume point
    /// needs. Nothing is read here: only a walk that decodes from the point
    /// reads the file and checks it (see `tarxz::inside`), so a restore, or
    /// a look at the journal, does not need it.
    fn locate_state(&mut self, paths: &Paths) -> Result<()> {
        let inside = self
            .resume
            .as_mut()
            .and_then(|r| r.stream.as_deref_mut())
            .and_then(|s| s.inside.as_mut())
            .expect("an inside point");
        let path = paths
            .state
            .get(usize::from(inside.slot))
            .ok_or_else(|| anyhow!("{} is damaged", paths.journal.display()))?;
        inside.state_file = Some(path.clone());
        Ok(())
    }

    /// Records that a run may save damaged entries and go on, which makes
    /// this a journal older builds refuse. See [`DAMAGED_VERSION`]. What
    /// [`Journal::load`] would refuse in such a journal is refused here, so
    /// that none is ever written.
    pub(crate) fn allow_damaged(&mut self, paths: &Paths) -> Result<()> {
        // Its version records the volumes' places, and this one would
        // replace it.
        if self.selected_volumes() {
            bail!(
                "saving damaged entries is not available for an archive whose parts are in \
                 several folders. Nothing was modified"
            );
        }
        if self.replace.is_some() {
            bail!(
                "damaged entries cannot be saved in an extraction that replaces existing files. \
                 Nothing was modified"
            );
        }
        if self.shared {
            bail!("damaged entries cannot be saved in a pack's restore. Nothing was modified");
        }
        self.skip_damaged = true;
        self.version = self.version_now();
        self.save(paths)
    }

    /// How a resumed run reads unflagged ZIP names: as the run that began
    /// did, explicit or detected. A journal without a record read them as
    /// CP437.
    pub(crate) fn name_mode(&self) -> NameMode {
        let recorded = self.names.unwrap_or(NameEncoding::Cp437);
        if self.names_explicit {
            NameMode::Explicit(recorded)
        } else {
            NameMode::Detected(recorded)
        }
    }

    /// The version a journal with these fields is written as, for any but
    /// selected volumes.
    fn version_now(&self) -> u32 {
        if self.fixed_zip64 {
            return FIXED_ZIP64_VERSION;
        }
        if !self.renamed.is_empty() {
            return RENAMED_VERSION;
        }
        if self.names_explicit {
            return EXPLICIT_NAMES_VERSION;
        }
        if self.names.is_some() {
            return NAMES_VERSION;
        }
        version_for(
            self.keep,
            self.replace.as_ref(),
            &self.case_folders,
            self.folders.is_some(),
            self.only.is_some(),
            self.skip_damaged,
            self.shared,
        )
    }

    /// The progress files this journal has next to the archive, for a
    /// message that says which ones to delete.
    pub(crate) fn side_files(&self, paths: &Paths) -> String {
        match self.folders {
            Some(_) => format!(
                "{}, {} and {}",
                paths.journal.display(),
                paths.tail.display(),
                paths.folders.display()
            ),
            None => format!("{} and {}", paths.journal.display(), paths.tail.display()),
        }
    }

    /// The journal is a file next to the archive, so anyone who could put
    /// the archive there could have written it too. Whatever it names may
    /// only be what an extraction of this archive touches: the archive's own
    /// volumes, and links inside the output folder. The output folder itself
    /// is checked by [`crate::session::check_output`].
    fn check_bound(&mut self, paths: &Paths) -> Result<()> {
        let side_files = self.side_files(paths);
        let foreign = || {
            anyhow!(
                "{} does not belong to {}, so it was not used and nothing was modified. If the \
                 archive was moved during an extraction, move it back to resume; otherwise \
                 delete {}",
                paths.journal.display(),
                paths.archive.display(),
                side_files
            )
        };
        if self.parts.is_empty() {
            return Err(foreign());
        }
        // A split ZIP's parts are read only through its own index; read as
        // one file, its offsets would point at the wrong bytes.
        let split = self.format == crate::archive::SPLIT_ZIP;
        if split != (storage::is_split_zip(&paths.archive) && self.parts.len() > 1) {
            return Err(foreign());
        }
        let rar = self.format == crate::archive::RAR;
        if self.selected_volumes() {
            // A restore may patch the archive in place, as it does in one
            // folder; the bytes it saved are checked below, and so are the
            // links, like any journal's.
            if self.resume.is_some()
                || (self.keep && self.restoring.is_some())
                || !paths.beside_archive()
                || !self.chosen_volumes(&paths.archive)
            {
                return Err(foreign());
            }
        } else {
            let count = self.parts.len();
            for i in 0..count {
                let Some(volume) = storage::volume_path_in(&paths.archive, i, count) else {
                    return Err(foreign());
                };
                if !fsutil::same_path(&volume, &self.parts[i].0) {
                    return Err(foreign());
                }
                // Everything opened, cut or deleted after this uses the path the
                // person opened, not the journal's spelling of it.
                self.parts[i].0 = volume;
            }
        }
        // Restore only ever saves bytes it overwrites inside the archive.
        let len = self
            .parts
            .iter()
            .try_fold(0u64, |sum, (_, l)| sum.checked_add(*l))
            .ok_or_else(|| anyhow!("{} is damaged", paths.journal.display()))?;
        if self.selected_volumes()
            && ((rar && self.tail_start != len)
                || self.tail_start > len
                || self.committed_len > len)
        {
            return Err(foreign());
        }
        let within = |(at, bytes): &(u64, Vec<u8>)| {
            at.checked_add(bytes.len() as u64)
                .is_some_and(|end| end <= len)
        };
        if self
            .restoring
            .as_ref()
            .is_some_and(|r| !r.iter().all(within))
        {
            bail!(
                "{} is damaged: it records bytes outside the archive. Nothing was modified",
                paths.journal.display()
            );
        }
        let inside = |p: &Path| {
            p.components().next().is_some()
                && p.components().all(|c| matches!(c, Component::Normal(_)))
        };
        if self.skipped_references.iter().any(|p| !inside(p)) {
            bail!(
                "{} records a skipped link outside the output folder",
                paths.journal.display()
            );
        }
        for link in &self.links {
            if !inside(&link.path) || (link.kind != LinkKind::Symbolic && !inside(&link.target)) {
                bail!(
                    "{} is damaged: it records a link outside the output folder. Nothing was \
                     modified",
                    paths.journal.display()
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The record of which file a run began on is read back from the disk,
    /// so the end of a sample in it need not fit a `u64`. One that is not
    /// inside the archive says nothing about it.
    #[test]
    fn a_held_sample_whose_end_overflows_is_no_part_of_the_archive() {
        let sample = |at, len| Sample {
            at,
            len,
            sha256: [0; 32],
        };
        for (at, len) in [(u64::MAX, 1), (1, u64::MAX), (u64::MAX, u64::MAX), (5, 6)] {
            assert!(sample(at, len).within(10).is_none(), "{len} bytes at {at}");
        }
        assert_eq!(sample(4, 6).within(10).unwrap().1, 10);

        let dir = tempfile::tempdir().unwrap();
        let paths = write(dir.path(), 3);
        fs::write(&paths.archive, b"saved tail").unwrap();
        let (journal, _) = Journal::load(&paths).unwrap();
        let mut identity =
            HeldIdentity::capture(&Storage::open(&paths.archive, false).unwrap()).unwrap();
        identity.near = Some(sample(u64::MAX, 1));
        identity.above = Some(sample(u64::MAX, 1));
        let file = fs::File::open(&paths.archive).unwrap();
        identity.check(&file, &journal).unwrap();
    }

    // Exercise the wrapper independently of which formats produce references.
    fn check_reference_version(paths: &Paths, base: u32) -> Journal {
        let (mut journal, _) = Journal::load(paths).unwrap();
        journal.skipped_references.insert("reference".into());
        journal.save(paths).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
        assert_eq!(saved["version"], RAR_REFERENCE_VERSION);
        assert_eq!(saved["base_version"], base);
        let (loaded, _) = Journal::load(paths).unwrap();
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&journal).unwrap()
        );
        loaded
    }

    #[test]
    fn reference_version_preserves_the_underlying_settings() {
        let tmp = tempfile::tempdir().unwrap();
        for (version, fields) in [
            (KEEP_VERSION, r#","keep":true"#),
            (CASE_VERSION, r#","case_folders":["a"]"#),
            (FOLDERS_VERSION, r#","folders":{"count":1,"crc":0}"#),
            (SELECT_VERSION, r#","keep":true,"only":["a"]"#),
            (DAMAGED_VERSION, r#","skip_damaged":true"#),
            (SHARED_VERSION, r#","shared":true"#),
            (NAMES_VERSION, r#","names":"cp932""#),
            (
                EXPLICIT_NAMES_VERSION,
                r#","names":"cp437","names_explicit":true"#,
            ),
            (RENAMED_VERSION, r#","renamed":[["a ","a_"]]"#),
        ] {
            check_reference_version(&write_with(tmp.path(), version, fields), version);
        }
    }

    #[test]
    fn rar_references_require_a_newer_reader_than_0_2_1() {
        const LAST_0_2_1: u64 = 20;
        let tmp = tempfile::tempdir().unwrap();
        for (version, fields) in [
            (VERSION, ""),
            (REPLACE_VERSION, r#","replace":{"moved":true}"#),
            (
                CHOOSE_VERSION,
                r#","replace":{"moved":true,"keep":["reference"]}"#,
            ),
            (
                MERGE_VERSION,
                r#","replace":{"merge":true,"moved":true,"both":["reference"]}"#,
            ),
            (LEAVE_ARCHIVE_VERSION, r#","leave_archive":true"#),
        ] {
            for (kind, hash, skipped) in [
                (LinkKind::Hard, Some([7; 32]), false),
                (LinkKind::Copy, None, false),
                (LinkKind::Hard, None, true),
            ] {
                let paths = write_with(tmp.path(), version, fields);
                let (mut journal, _) = Journal::load(&paths).unwrap();
                journal.format = crate::archive::RAR.to_owned();
                journal.links.push(Link {
                    path: "reference".into(),
                    target: "source".into(),
                    kind,
                    target_hash: hash,
                    copy_mode: None,
                    copy_mtime: None,
                });
                if skipped {
                    journal.skipped_references.insert("reference".into());
                }
                journal.save(&paths).unwrap();
                let saved: serde_json::Value =
                    serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
                assert!(saved["version"].as_u64().unwrap() > LAST_0_2_1);
                assert_eq!(saved["version"], 23);
                assert_eq!(saved["base_version"], version);
                let (loaded, _) = Journal::load(&paths).unwrap();
                assert_eq!(loaded.replace, journal.replace);
                assert_eq!(loaded.leave_archive, journal.leave_archive);
                assert_eq!(loaded.skipped_references, journal.skipped_references);
                assert!(loaded.links[0].kind == kind);
                assert_eq!(loaded.links[0].target_hash, hash);
            }
        }
    }

    #[test]
    fn merge_journals_require_the_new_reader_before_and_after_moving_files() {
        let tmp = tempfile::tempdir().unwrap();
        for moved in [false, true] {
            let fields =
                format!(r#","replace":{{"merge":true,"moved":{moved},"both":["photo.jpg"]}}"#);
            assert!(Journal::load(&write_with(tmp.path(), CHOOSE_VERSION, &fields)).is_err());
            let paths = write_with(tmp.path(), MERGE_VERSION, &fields);
            let (journal, _) = Journal::load(&paths).unwrap();
            journal.save(&paths).unwrap();
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(paths.journal).unwrap()).unwrap();
            assert_eq!(saved["version"], MERGE_VERSION);
        }
        assert!(Journal::load(&write(tmp.path(), MERGE_VERSION)).is_err());
    }

    fn write(dir: &Path, version: u32) -> Paths {
        write_with(dir, version, "")
    }

    fn write_with(dir: &Path, version: u32, extra: &str) -> Paths {
        let paths = Paths::for_archive(&dir.join("game.zip"));
        let tail = b"saved tail";
        fs::write(&paths.tail, tail).unwrap();
        let json = format!(
            r#"{{"version":{version},"format":"zip","parts":[[{},{}]],"tail_start":0,
                "tail_crc":{},"output":"out","total_size":0,"committed_len":0,"links":[]{extra}}}"#,
            serde_json::to_string(&dir.join("game.zip")).unwrap(),
            tail.len(),
            crc32fast::hash(tail)
        );
        fs::write(&paths.journal, json).unwrap();
        paths
    }

    #[cfg(feature = "rar")]
    #[test]
    fn selected_volumes_versions_accept_only_their_own_settings() {
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("game.part1.rar");
        let other = dir.path().join("other");
        fs::create_dir(&other).unwrap();
        let continuation = other.join("game.part2.rar");
        let output = dir.path().join("out");
        let parts = vec![(archive.clone(), 5), (continuation, 5)];
        for (part, _) in &parts {
            fs::write(part, b"input").unwrap();
        }
        let paths = Paths::for_archive(&archive);
        fs::write(&paths.tail, []).unwrap();

        for (version, keep) in [
            (SELECTED_KEEP_VERSION, true),
            (SELECTED_IN_PLACE_VERSION, false),
        ] {
            let files: Vec<_> = parts
                .iter()
                .map(|(path, _)| fs::File::open(path).unwrap())
                .collect();
            let bindings: Vec<_> = files
                .iter()
                .map(|file| VolumeBinding::capture(file).unwrap())
                .collect();
            let samples = if keep {
                files
                    .iter()
                    .map(|file| crate::archive::bound_volume::kept_sample(file, 5).unwrap())
                    .collect()
            } else {
                Vec::new()
            };
            crate::chosen::remember(
                &archive,
                &output,
                Some(parts.clone()),
                (!keep).then_some(bindings.as_slice()),
                samples,
            )
            .unwrap();
            let record = json!({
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
            fs::write(&paths.journal, serde_json::to_vec(&record).unwrap()).unwrap();
            let (journal, _) = Journal::load(&paths).unwrap();
            assert_eq!(journal.version, version);
            assert_eq!(journal.keep, keep);
            assert_eq!(journal.active_parts(), parts);
            let loaded = check_reference_version(&paths, version);
            assert!(loaded.selected_volumes());
            assert!(loaded.volume_bindings().unwrap() == (!keep).then_some(bindings.clone()));
            if keep {
                assert_eq!(loaded.kept_volume_samples().unwrap().len(), parts.len());
            }
            let wrapped: serde_json::Value =
                serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
            let mut early = wrapped.clone();
            early.as_object_mut().unwrap().remove("base_version");
            fs::write(&paths.journal, serde_json::to_vec(&early).unwrap()).unwrap();
            assert_eq!(Journal::load(&paths).unwrap().0.version, version);

            // Version 22 wraps the selected-volume version. A split RPM
            // can reach this state when kept. Exercise the in-place binding
            // too, independently of which formats support hard links today.
            let mut pending = journal;
            pending.format = "rpm".into();
            pending.done = true;
            pending.links_retired_before_settle = true;
            pending.replace = Some(Replace {
                both: vec!["a".into()],
                ..replace(true)
            });
            pending.links.push(Link {
                path: "b".into(),
                target: "a".into(),
                kind: LinkKind::Hard,
                target_hash: None,
                copy_mode: None,
                copy_mtime: None,
            });
            let id = crate::platform::path_identity(&archive).unwrap();
            pending
                .owned
                .insert("a".into(), crate::ownership::Created::finished(id));
            pending.save(&paths).unwrap();
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
            assert_eq!(saved["version"], PENDING_TARGETS_VERSION);
            assert_eq!(saved["pending_base_version"], version);
            let (mut nested, _) = Journal::load(&paths).unwrap();
            nested.format = crate::archive::RAR.into();
            nested.links[0].target_hash = Some([7; 32]);
            nested.save(&paths).unwrap();
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
            assert_eq!(saved["version"], RAR_REFERENCE_VERSION);
            assert_eq!(saved["base_version"], PENDING_TARGETS_VERSION);
            assert_eq!(saved["pending_base_version"], version);
            let (mut resumed, _) = Journal::load(&paths).unwrap();
            assert!(resumed.selected_volumes());
            assert_eq!(resumed.version, version);
            assert_eq!(resumed.active_parts(), parts);
            assert!(
                resumed.volume_bindings().unwrap().as_deref()
                    == (!keep).then_some(bindings.as_slice())
            );
            // A kept archive never frees volumes. Exercise the full stack
            // on the in-place record, independently of the format's policy.
            if !keep {
                let volume = json!({"id":7, "kept":5, "kept_sha256":"ab".repeat(32)});
                resumed.volumes_out =
                    Some(serde_json::from_value(json!([volume, volume])).unwrap());
                resumed.save(&paths).unwrap();
                let (loaded, _) = Journal::load(&paths).unwrap();
                assert_eq!(loaded.version, SELECTED_IN_PLACE_VERSION);
                assert_eq!(loaded.active_parts(), parts);
                assert!(loaded.volume_bindings().unwrap().as_deref() == Some(bindings.as_slice()));
                resumed.volumes_out = None;
            }
            resumed.links.clear();
            resumed.owned.clear();
            resumed.save(&paths).unwrap();
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
            assert_eq!(saved["version"], version);

            for (field, value) in [
                ("shared", json!(true)),
                ("skip_damaged", json!(true)),
                (
                    "damaged",
                    json!([{"path":"file","size":4,"saved":2,"why":"decode"}]),
                ),
                ("keep", json!(!keep)),
            ] {
                for mut incompatible in [record.clone(), wrapped.clone()] {
                    incompatible[field] = value.clone();
                    fs::write(&paths.journal, serde_json::to_vec(&incompatible).unwrap()).unwrap();
                    let error = Journal::load(&paths).err().expect("the setting is refused");
                    assert!(
                        error.to_string().contains("is damaged"),
                        "{version} {field}: {error}"
                    );
                }
            }
        }
        crate::chosen::forget(&archive);
    }

    /// The stub of a split ZIP's extraction never goes over the journal of
    /// its `.zip` extracted on its own; a stub an earlier run left is
    /// written over, and only a stub is removed.
    #[test]
    fn a_stub_never_replaces_a_journal() {
        let dir =
            std::env::temp_dir().join(format!("hatchzip-journal-stub-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let lone = write(&dir, 3);
        let before = fs::read(&lone.journal).unwrap();
        let split = Paths::for_archive(&dir.join("game.z01"));
        assert_eq!(split.stub.as_deref(), Some(lone.journal.as_path()));

        let err = split.write_stub().unwrap_err().to_string();
        assert!(
            err.contains("already has an extraction in progress"),
            "{err}"
        );
        assert!(split.check_stub().is_err());
        split.remove_stub().unwrap();
        assert_eq!(fs::read(&lone.journal).unwrap(), before);

        fs::remove_file(&lone.journal).unwrap();
        split.write_stub().unwrap();
        split.check_stub().unwrap();
        split.write_stub().unwrap();
        split.remove_stub().unwrap();
        assert!(!lone.journal.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Only an extraction that keeps the archive writes version 4, so older
    /// builds, which would truncate it, refuse it; in-place runs stay at 3.
    #[test]
    fn keeping_the_archive_is_version_4_and_only_that_is() {
        let dir =
            std::env::temp_dir().join(format!("hatchzip-journal-keep-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let (journal, _) = Journal::load(&write_with(&dir, 4, r#","keep":true"#)).unwrap();
        assert!(journal.keep);
        assert_eq!(journal.version, KEEP_VERSION);
        let saved = serde_json::to_string(&journal).unwrap();
        assert!(saved.contains(r#""version":4"#) && saved.contains(r#""keep":true"#));

        let (journal, _) = Journal::load(&write(&dir, 3)).unwrap();
        assert!(!journal.keep);
        assert!(
            !serde_json::to_string(&journal)
                .unwrap()
                .contains(r#""keep":"#)
        );

        // A mismatch means someone edited the file.
        assert!(Journal::load(&write(&dir, 4)).is_err());
        assert!(Journal::load(&write_with(&dir, 3, r#","keep":true"#)).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Replacing files is version 5 whether the archive is kept or not, and
    /// no other journal may say it replaces anything.
    #[test]
    fn replacing_files_is_version_5_and_only_that_is() {
        let dir =
            std::env::temp_dir().join(format!("hatchzip-journal-replace-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let moving = r#","replace":{"moved":false}"#;
        let (journal, _) = Journal::load(&write_with(&dir, 5, moving)).unwrap();
        assert_eq!(journal.replace, Some(replace(false)));
        assert!(!journal.keep);
        let saved = serde_json::to_string(&journal).unwrap();
        assert!(saved.contains(r#""version":5"#), "{saved}");
        assert!(!saved.contains("both"), "{saved}");

        let kept = r#","keep":true,"replace":{"moved":true}"#;
        let (journal, _) = Journal::load(&write_with(&dir, 5, kept)).unwrap();
        assert!(journal.keep && journal.replace == Some(replace(true)));
        assert_eq!(journal.version, REPLACE_VERSION);

        assert!(Journal::load(&write(&dir, 5)).is_err());
        assert!(Journal::load(&write_with(&dir, 3, moving)).is_err());
        assert!(Journal::load(&write_with(&dir, 4, &format!(r#","keep":true{moving}"#))).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fixed_zip64_split_journals_write_version_27_and_reject_mismatches() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let write_split = |version: u32, extra: &str| {
            let paths = Paths::for_archive(&dir.join("set.z01"));
            let tail = b"saved tail";
            fs::write(&paths.tail, tail).unwrap();
            let json = format!(
                r#"{{"version":{version},"format":"split-zip","parts":[[{},5],[{},{}]],"tail_start":5,"tail_crc":{},"output":"out","total_size":0,"committed_len":0,"links":[]{extra}}}"#,
                serde_json::to_string(&dir.join("set.z01")).unwrap(),
                serde_json::to_string(&dir.join("set.zip")).unwrap(),
                tail.len(),
                crc32fast::hash(tail)
            );
            fs::write(&paths.journal, json).unwrap();
            paths
        };

        let paths = write_split(FIXED_ZIP64_VERSION, r#","fixed_zip64":true,"keep":true"#);
        let (journal, _) = Journal::load(&paths).unwrap();
        assert!(journal.fixed_zip64);
        assert!(journal.keep);
        assert_eq!(journal.version, FIXED_ZIP64_VERSION);
        journal.save(&paths).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
        assert_eq!(saved["version"], FIXED_ZIP64_VERSION);
        assert_eq!(saved["fixed_zip64"], true);

        assert!(Journal::load(&write_split(FIXED_ZIP64_VERSION, "")).is_err());
        assert!(Journal::load(&write_split(VERSION, r#","fixed_zip64":true"#)).is_err());
        assert!(
            Journal::load(&write_with(
                dir,
                FIXED_ZIP64_VERSION,
                r#","fixed_zip64":true"#
            ))
            .is_err()
        );
    }

    /// A run left to its front end is version 16 from its first journal to
    /// its last, whatever else it records, so older builds refuse it as
    /// newer instead of deleting the archive by its path once every entry is
    /// out; no other version leaves the archive, and only a finished run
    /// left to its front end is emptied.
    #[test]
    fn leaving_the_archive_is_version_16_and_only_that_is() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let leaving = r#","leave_archive":true"#;
        for stage in ["", r#","done":true"#, r#","done":true,"emptied":true"#] {
            for (version, extra) in [
                (VERSION, ""),
                (
                    FOLDERS_VERSION,
                    r#","folders":{"count":1,"crc":0},"folders_left":true"#,
                ),
                (REPLACE_VERSION, r#","replace":{"moved":true}"#),
                (DAMAGED_VERSION, r#","skip_damaged":true"#),
                (NAMES_VERSION, r#","names":"cp932""#),
            ] {
                let fields = format!("{leaving}{stage}{extra}");
                let paths = write_with(dir, LEAVE_ARCHIVE_VERSION, &fields);
                let (journal, _) =
                    Journal::load(&paths).unwrap_or_else(|e| panic!("{fields}: {e}"));
                assert!(journal.leave_archive, "{fields}");
                assert_eq!(journal.emptied, stage.contains("emptied"), "{fields}");
                assert_eq!(journal.version, version, "{fields}");
                journal.save(&paths).unwrap();
                let saved: serde_json::Value =
                    serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
                assert_eq!(saved["version"], LEAVE_ARCHIVE_VERSION, "{fields}");
                // At the version they need otherwise, the fields load as
                // before, but never with the archive left to the front end.
                let paths = write_with(dir, version, &format!("{stage}{extra}"));
                assert_eq!(
                    Journal::load(&paths).is_ok(),
                    !stage.contains("emptied"),
                    "{fields}"
                );
                let err = Journal::load(&write_with(dir, version, &fields))
                    .err()
                    .unwrap();
                assert!(
                    format!("{err:#}").contains("is damaged"),
                    "{fields}: {err:#}"
                );
            }
        }
        // A 7z point in a run left to its front end keeps version 16 too.
        let point = r#","resume":{"unit":0,"written":0,"bit":0,"crc":0,"stream":{"kind":"7z","member_start":false,"member_crc":0,"member_len":0,"window":"","tar_pos":0,"at":"boundary"}}"#;
        let write_7z = |version: u32, extra: &str| {
            let paths = write_with(dir, version, extra);
            let text = fs::read_to_string(&paths.journal).unwrap();
            fs::write(
                &paths.journal,
                text.replace(r#""format":"zip""#, r#""format":"7z""#),
            )
            .unwrap();
            paths
        };
        let paths = write_7z(LEAVE_ARCHIVE_VERSION, &format!("{leaving}{point}"));
        let (journal, _) = Journal::load(&paths).unwrap();
        assert!(journal.sevenz_point() && journal.leave_archive);
        journal.save(&paths).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
        assert_eq!(saved["version"], LEAVE_ARCHIVE_VERSION);
        check_reference_version(&paths, LEAVE_ARCHIVE_VERSION);
        check_reference_version(&write_7z(SEVENZ_POINT_VERSION, point), SEVENZ_POINT_VERSION);
        for refused in [
            write_7z(SEVENZ_POINT_VERSION, &format!("{leaving}{point}")),
            write_7z(LEAVE_ARCHIVE_VERSION, point),
            // Version 16 without the archive left to the front end.
            write_with(dir, LEAVE_ARCHIVE_VERSION, ""),
            write_with(dir, LEAVE_ARCHIVE_VERSION, r#","done":true,"emptied":true"#),
            // Emptied before every entry is out.
            write_with(
                dir,
                LEAVE_ARCHIVE_VERSION,
                r#","leave_archive":true,"emptied":true"#,
            ),
            // A kept archive is never left to the front end.
            write_with(
                dir,
                LEAVE_ARCHIVE_VERSION,
                r#","keep":true,"leave_archive":true"#,
            ),
        ] {
            let err = Journal::load(&refused).err().unwrap();
            assert!(format!("{err:#}").contains("is damaged"), "{err:#}");
        }
    }

    /// A point inside an xz block loads at version 17, or 18 in a run left
    /// to its front end, and at no other: never 16, which 0.2.0 reads. A
    /// load notes its snapshot file without reading it, so a restore, or a
    /// look at the journal, works with the file gone.
    #[test]
    fn a_point_inside_an_xz_block_loads_only_at_its_own_versions() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let point = r#","resume":{"unit":0,"written":0,"bit":8000,"crc":0,"stream":{"kind":"xz","member_start":false,"member_crc":0,"member_len":0,"window":"","tar_pos":7000,"at":"boundary","inside":{"out":7000,"check":1,"dict":65536,"slot":1,"len":3,"sha256":"00","next_len":0,"next_sha256":"00"}}}"#;
        let leaving = r#","leave_archive":true"#;
        let write_xz = |version: u32, extra: &str| {
            let paths = write_with(dir, version, extra);
            let text = fs::read_to_string(&paths.journal).unwrap();
            fs::write(
                &paths.journal,
                text.replace(r#""format":"zip""#, r#""format":"tar.xz""#),
            )
            .unwrap();
            paths
        };
        for (version, extra) in [
            (INSIDE_POINT_VERSION, point.to_owned()),
            (LEAVE_INSIDE_VERSION, format!("{leaving}{point}")),
        ] {
            let paths = write_xz(version, &extra);
            assert!(!paths.state.iter().any(|p| p.exists()));
            let (journal, _) = Journal::load(&paths).unwrap_or_else(|e| panic!("{version}: {e}"));
            let inside = journal.inside().unwrap();
            assert_eq!(inside.state_file.as_ref(), Some(&paths.state[1]));
            journal.save(&paths).unwrap();
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
            assert_eq!(saved["version"], version);
            check_reference_version(&paths, version);
        }
        for refused in [
            write_xz(LEAVE_ARCHIVE_VERSION, &format!("{leaving}{point}")),
            write_xz(INSIDE_POINT_VERSION, &format!("{leaving}{point}")),
            write_xz(LEAVE_INSIDE_VERSION, point),
            write_xz(INSIDE_POINT_VERSION, ""),
            write_xz(LEAVE_INSIDE_VERSION, leaving),
            write_with(dir, INSIDE_POINT_VERSION, point),
            write_xz(3, point),
        ] {
            let err = Journal::load(&refused).err().unwrap();
            assert!(format!("{err:#}").contains("is damaged"), "{err:#}");
        }
    }

    /// A point in a solid RAR loads at version 25, or 26 in a run left to its
    /// front end, and so does a finished set whose volumes are left to
    /// delete. Preview journals upgrade on save. A different format or
    /// an inconsistent volume record must never load.
    #[test]
    fn a_solid_rar_point_loads_only_at_its_own_versions() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let sum = "ab".repeat(32);
        let volumes = |kept: u32| {
            format!(r#"[{{"id":7,"kept":{kept},"kept_sha256":"{sum}","headers_sha256":"{sum}"}}]"#)
        };
        let resume = |kind: &str, rar: &str| {
            format!(
                r#","resume":{{"unit":0,"written":0,"bit":8000,"crc":0,"stream":{{"kind":"{kind}","member_start":false,"member_crc":0,"member_len":0,"window":"","tar_pos":0,"at":"boundary","inside":{{"out":0,"check":0,"dict":262144,"slot":1,"len":3,"sha256":"00","next_len":0,"next_sha256":"00"}}{rar}}}}}"#
            )
        };
        let point = resume("rar", &format!(r#","rar":{}"#, volumes(5)));
        let out = format!(r#","done":true,"volumes_out":{}"#, volumes(5));
        let leaving = r#","leave_archive":true"#;
        let write_rar = |version: u32, extra: &str| {
            let paths = write_with(dir, version, extra);
            let text = fs::read_to_string(&paths.journal).unwrap();
            let text = text.replace(r#""format":"zip""#, r#""format":"rar""#);
            fs::write(&paths.journal, text).unwrap();
            paths
        };
        for (version, extra) in [
            (RAR_POINT_VERSION, point.clone()),
            (
                RAR_POINT_VERSION,
                format!(r#"{point},"renamed":[["a ","a_"]],"rename_trailing":true"#),
            ),
            (LEAVE_RAR_VERSION, format!("{leaving}{point}")),
            (RAR_POINT_VERSION, out.clone()),
        ] {
            let paths = write_rar(version, &extra);
            let (journal, _) = Journal::load(&paths).unwrap_or_else(|e| panic!("{version}: {e}"));
            if let Some(inside) = journal.inside() {
                assert_eq!(inside.state_file.as_ref(), Some(&paths.state[1]));
            }
            assert!(!journal.inside_point());
            journal.save(&paths).unwrap();
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
            assert_eq!(saved["version"], version);
            // 0.2.1 accepts versions through 20.
            assert!(saved["version"].as_u64().unwrap() > 20);
            let (loaded, _) = Journal::load(&paths).unwrap();
            assert_eq!(loaded.version, journal.version);
        }
        let paths = write_rar(RAR_POINT_VERSION, &out);
        let (mut nested, _) = Journal::load(&paths).unwrap();
        nested.links_retired_before_settle = true;
        nested.replace = Some(Replace {
            both: vec!["a".into()],
            ..replace(true)
        });
        nested.version = nested.version_now();
        let id = crate::platform::path_identity(&paths.journal).unwrap();
        nested
            .owned
            .insert("a".into(), crate::ownership::Created::finished(id));
        nested.skipped_references.insert("b".into());
        nested.save(&paths).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
        assert_eq!(saved["version"], RAR_POINT_VERSION);
        assert_eq!(saved["rar_base_version"], RAR_REFERENCE_VERSION);
        assert_eq!(saved["base_version"], PENDING_TARGETS_VERSION);
        assert_eq!(saved["pending_base_version"], nested.version);
        let (loaded, _) = Journal::load(&paths).unwrap();
        assert_eq!(loaded.version, nested.version);
        assert!(loaded.volumes_out.is_some());
        for (old, new, extra) in [
            (21, RAR_POINT_VERSION, point.clone()),
            (22, LEAVE_RAR_VERSION, format!("{leaving}{point}")),
            (20, RAR_POINT_VERSION, point.clone()),
            (20, RAR_POINT_VERSION, out.clone()),
            (21, LEAVE_RAR_VERSION, format!("{leaving}{point}")),
        ] {
            let paths = write_rar(old, &extra);
            let (journal, _) = Journal::load(&paths).unwrap();
            journal.save(&paths).unwrap();
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
            assert_eq!(saved["version"], new);
        }
        let wrong = resume("xz", &format!(r#","rar":{}"#, volumes(5)));
        let huge = resume("rar", &format!(r#","rar":{}"#, volumes(11)));
        // Each write replaces the same journal. Load it before the next case.
        let refuses = |refused: Paths| {
            let text = fs::read_to_string(&refused.journal).unwrap();
            let err = Journal::load(&refused)
                .err()
                .unwrap_or_else(|| panic!("{text}"));
            assert!(format!("{err:#}").contains("is damaged"), "{err:#}: {text}");
        };
        refuses(write_rar(VERSION, &point));
        refuses(write_rar(INSIDE_POINT_VERSION, &point));
        refuses(write_rar(
            LEAVE_ARCHIVE_VERSION,
            &format!("{leaving}{point}"),
        ));
        refuses(write_rar(20, &format!("{leaving}{point}")));
        refuses(write_rar(LEAVE_RAR_VERSION, &point));
        refuses(write_rar(VERSION, &out));
        refuses(write_rar(RAR_POINT_VERSION, ""));
        refuses(write_rar(RAR_POINT_VERSION, &resume("rar", "")));
        refuses(write_rar(RAR_POINT_VERSION, &format!("{point}{out}")));
        refuses(write_rar(
            RAR_POINT_VERSION,
            &format!(r#"{point},"done":true"#),
        ));
        refuses(write_rar(RAR_POINT_VERSION, &wrong));
        refuses(write_rar(RAR_POINT_VERSION, &huge));
        refuses(write_with(dir, RAR_POINT_VERSION, &point));
    }

    /// A point inside a zstd frame loads at version 17 for a `.tar.zst` or a
    /// `.zst` holding one file, its XXH64 state saved back as it was, and
    /// for no other format.
    #[test]
    fn a_point_inside_a_zstd_frame_loads_for_zstd_only() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let xxh64 = "ab".repeat(crate::archive::tarzst_xxh64_len());
        let point = format!(
            r#","resume":{{"unit":0,"written":0,"bit":8000,"crc":0,"stream":{{"kind":"zstd","member_start":false,"member_crc":0,"member_len":0,"window":"","tar_pos":7000,"at":"boundary","inside":{{"out":7000,"check":0,"dict":65536,"xxh64":"{xxh64}","slot":0,"len":3,"sha256":"00","next_len":0,"next_sha256":"00"}}}}}}"#
        );
        let write_as = |format: &str| {
            let paths = write_with(dir, INSIDE_POINT_VERSION, &point);
            let text = fs::read_to_string(&paths.journal).unwrap();
            fs::write(
                &paths.journal,
                text.replace(r#""format":"zip""#, &format!(r#""format":"{format}""#)),
            )
            .unwrap();
            paths
        };
        for format in ["tar.zst", "zst"] {
            let paths = write_as(format);
            let (journal, _) = Journal::load(&paths).unwrap_or_else(|e| panic!("{format}: {e}"));
            let inside = journal.inside().unwrap();
            assert_eq!(inside.state_file.as_ref(), Some(&paths.state[0]));
            assert_eq!(inside.xxh64, vec![0xab; crate::archive::tarzst_xxh64_len()]);
            journal.save(&paths).unwrap();
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
            assert_eq!(saved["version"], INSIDE_POINT_VERSION);
            assert_eq!(saved["resume"]["stream"]["inside"]["xxh64"], xxh64.as_str());
        }
        for format in ["tar.gz", "tar.bz2", "7z"] {
            let err = Journal::load(&write_as(format)).err().unwrap();
            assert!(
                format!("{err:#}").contains("is damaged"),
                "{format}: {err:#}"
            );
        }
    }

    fn replace(moved: bool) -> Replace {
        Replace {
            merge: false,
            moved,
            keep: Vec::new(),
            both: Vec::new(),
        }
    }

    /// Names read as anything but CP437 are version 14, whatever else the
    /// run does, so older builds refuse it; no other version records them,
    /// and CP437, which needs no record, is never one.
    #[test]
    fn names_read_otherwise_are_version_14_and_only_that_is() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        for extra in [
            r#","names":"cp932""#,
            r#","names":"gbk","keep":true"#,
            r#","names":"euc-kr","keep":true,"only":["a"]"#,
            r#","names":"cp866","skip_damaged":true"#,
            r#","names":"cp857""#,
            r#","names":"big5","replace":{"moved":false}"#,
        ] {
            let paths = write_with(dir, NAMES_VERSION, extra);
            let (mut journal, _) = Journal::load(&paths).unwrap_or_else(|e| panic!("{extra}: {e}"));
            assert_eq!(journal.version, NAMES_VERSION, "{extra}");
            assert!(journal.names.is_some());
            if !journal.skip_damaged && journal.replace.is_none() {
                // Saving damaged entries keeps the version that records names.
                journal.allow_damaged(&paths).unwrap();
                assert_eq!(Journal::load(&paths).unwrap().0.version, NAMES_VERSION);
            }
        }
        assert!(Journal::load(&write(dir, NAMES_VERSION)).is_err());
        assert!(Journal::load(&write_with(dir, NAMES_VERSION, r#","names":"cp437""#)).is_err());
        assert!(Journal::load(&write_with(dir, VERSION, r#","names":"cp932""#)).is_err());
        assert!(
            Journal::load(&write_with(
                dir,
                KEEP_VERSION,
                r#","names":"cp932","keep":true"#
            ))
            .is_err()
        );
        let tar = write_with(dir, NAMES_VERSION, r#","names":"cp932""#);
        let json = fs::read_to_string(&tar.journal).unwrap();
        fs::write(
            &tar.journal,
            json.replace(r#""format":"zip""#, r#""format":"tar""#),
        )
        .unwrap();
        assert!(Journal::load(&tar).is_err());
    }

    /// An extraction into a folder that is in use is version 11, which an
    /// older build refuses rather than deleting what it finds there. It is
    /// written whatever else the run does, never keeps the archive or
    /// selects, and no other version may say it shares its folder.
    #[test]
    fn a_shared_folder_is_version_11_and_only_that_is() {
        let dir =
            std::env::temp_dir().join(format!("hatchzip-journal-shared-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let shared = r#","shared":true"#;
        let (journal, _) = Journal::load(&write_with(&dir, SHARED_VERSION, shared)).unwrap();
        assert!(journal.shared && journal.version == SHARED_VERSION);
        assert!(serde_json::to_string(&journal).unwrap().contains(shared));

        let moved = r#","shared":true,"replace":{"moved":true,"keep":["a.txt"],"both":["b"]}"#;
        let (journal, _) = Journal::load(&write_with(&dir, SHARED_VERSION, moved)).unwrap();
        assert!(journal.shared && journal.replace.is_some());

        assert!(Journal::load(&write(&dir, SHARED_VERSION)).is_err());
        let kept = r#","shared":true,"keep":true"#;
        assert!(Journal::load(&write_with(&dir, SHARED_VERSION, kept)).is_err());
        let only = r#","shared":true,"keep":true,"only":["a.txt"]"#;
        assert!(Journal::load(&write_with(&dir, SHARED_VERSION, only)).is_err());
        // A shared run never saves damaged entries, so neither flag nor a
        // list of them is read at the shared version.
        let skips = r#","shared":true,"skip_damaged":true"#;
        assert!(Journal::load(&write_with(&dir, SHARED_VERSION, skips)).is_err());
        let damaged = r#","shared":true,"damaged":[
            {"path":"a","size":9,"saved":4,"why":"decode"}]"#;
        assert!(Journal::load(&write_with(&dir, SHARED_VERSION, damaged)).is_err());
        for older in [
            VERSION,
            REPLACE_VERSION,
            CHOOSE_VERSION,
            CASE_VERSION,
            FOLDERS_VERSION,
            SELECT_VERSION,
            DAMAGED_VERSION,
        ] {
            assert!(Journal::load(&write_with(&dir, older, shared)).is_err());
        }
        // Nor one that would be read at the damaged version without it.
        let skipping = r#","skip_damaged":true"#;
        assert!(Journal::load(&write_with(&dir, DAMAGED_VERSION, skipping)).is_ok());
        let both = r#","skip_damaged":true,"shared":true"#;
        assert!(Journal::load(&write_with(&dir, DAMAGED_VERSION, both)).is_err());
        // And a resume asked to save damaged entries leaves a shared run as
        // it was.
        let paths = write_with(&dir, SHARED_VERSION, shared);
        let (mut journal, _) = Journal::load(&paths).unwrap();
        assert!(journal.allow_damaged(&paths).is_err());
        assert!(!journal.skip_damaged);
        assert_eq!(journal.version, SHARED_VERSION);
        let (journal, _) = Journal::load(&paths).unwrap();
        assert!(journal.shared && !journal.skip_damaged);
        let (plain, _) = Journal::load(&write(&dir, 3)).unwrap();
        assert!(!plain.shared);
        assert!(
            !serde_json::to_string(&plain)
                .unwrap()
                .contains(r#""shared""#)
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Keeping some existing files is version 6, which an older build
    /// refuses rather than deleting the files kept.
    #[test]
    fn choosing_per_file_is_version_6_and_only_that_is() {
        let dir =
            std::env::temp_dir().join(format!("hatchzip-journal-choose-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let chose = r#","replace":{"moved":false,"keep":["a.txt"],"both":["b/c.txt"]}"#;
        let (journal, _) = Journal::load(&write_with(&dir, 6, chose)).unwrap();
        let r = journal.replace.as_ref().unwrap();
        assert_eq!(r.keep, [PathBuf::from("a.txt")]);
        assert_eq!(r.both, [PathBuf::from("b/c.txt")]);
        assert_eq!(journal.version, CHOOSE_VERSION);

        assert!(Journal::load(&write_with(&dir, 5, chose)).is_err());
        assert!(Journal::load(&write_with(&dir, 6, r#","replace":{"moved":false}"#)).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Folders where names differ only in case come with their own version,
    /// alongside anything else a run does, and stay inside the output folder.
    #[test]
    fn reads_case_folders_at_their_version_only() {
        let dir =
            std::env::temp_dir().join(format!("hatchzip-journal-case-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        for fields in [
            r#","case_folders":["","a/b"]"#,
            r#","case_folders":["a"],"keep":true"#,
            r#","case_folders":["a"],"replace":{"moved":false}"#,
        ] {
            let (journal, _) = Journal::load(&write_with(&dir, 7, fields)).unwrap();
            assert_eq!(journal.version, CASE_VERSION, "{fields}");
        }
        assert!(Journal::load(&write_with(&dir, 7, "")).is_err());
        assert!(Journal::load(&write_with(&dir, 3, r#","case_folders":["a"]"#)).is_err());
        assert!(Journal::load(&write_with(&dir, 3, r#","case_beyond_ascii":true"#)).is_err());
        assert!(Journal::load(&write_with(&dir, 7, r#","case_folders":["../a"]"#)).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Saved folders make a journal version 8 whatever else the run does, and
    /// no other journal may claim them.
    #[test]
    fn saved_folders_are_version_8_and_only_that_is() {
        let dir =
            std::env::temp_dir().join(format!("hatchzip-journal-folders-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let list = [crate::folders::Folder {
            path: PathBuf::from("docs"),
            mode: Some(0o750),
            mtime: None,
        }];
        let saved = crate::folders::save(&dir.join("game.zip.hatchzip-folders"), &list)
            .unwrap()
            .unwrap();
        let folders = &format!(
            r#","folders":{{"count":{},"crc":{}}}"#,
            saved.count, saved.crc
        );
        let (journal, _) = Journal::load(&write_with(&dir, 8, folders)).unwrap();
        assert_eq!(journal.version, FOLDERS_VERSION);
        let kept = format!(r#","keep":true,"replace":{{"moved":true,"keep":["a.txt"]}}{folders}"#);
        let (journal, _) = Journal::load(&write_with(&dir, 8, &kept)).unwrap();
        assert!(journal.keep && journal.replace.as_ref().is_some_and(Replace::chose));
        assert_eq!(journal.version, FOLDERS_VERSION);

        // A run can have both names that differ only in case and folders.
        let both = format!(r#","case_folders":["a"],"case_beyond_ascii":true{folders}"#);
        let (journal, _) = Journal::load(&write_with(&dir, 8, &both)).unwrap();
        assert_eq!(journal.case_folders, [PathBuf::from("a")]);
        assert!(journal.case_beyond_ascii && journal.folders.is_some());
        assert_eq!(journal.version, FOLDERS_VERSION);

        assert!(Journal::load(&write_with(&dir, 8, "")).is_err());
        assert!(Journal::load(&write_with(&dir, 3, folders)).is_err());
        assert!(Journal::load(&write_with(&dir, 7, folders)).is_err());
        let both = format!(r#","case_folders":["a"]{folders}"#);
        assert!(Journal::load(&write_with(&dir, 7, &both)).is_err());
        let ascii = format!(r#","case_beyond_ascii":true{folders}"#);
        assert!(Journal::load(&write_with(&dir, 8, &ascii)).is_err());
        let outside = format!(r#","case_folders":["../a"]{folders}"#);
        assert!(Journal::load(&write_with(&dir, 8, &outside)).is_err());
        assert!(Journal::load(&write_with(&dir, 3, r#","folders_left":true"#)).is_err());

        // A resume checks the list up front, not when it is read at the very
        // end, and only a resume does.
        fs::write(dir.join("game.zip.hatchzip-folders"), b"[]").unwrap();
        let paths = write_with(&dir, 8, folders);
        let (journal, _) = Journal::load(&paths).unwrap();
        assert!(journal.check_folders(&paths).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    /// A selection makes a journal version 9 whatever else the run does,
    /// always with the archive kept, and no other journal may hold one.
    #[test]
    fn a_selection_is_version_9_and_only_that_is() {
        let dir =
            std::env::temp_dir().join(format!("hatchzip-journal-only-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let only = r#","keep":true,"only":["docs","bin/tool"]"#;
        let (journal, _) = Journal::load(&write_with(&dir, 9, only)).unwrap();
        assert_eq!(
            journal.only,
            Some(vec![PathBuf::from("docs"), PathBuf::from("bin/tool")])
        );
        assert_eq!(journal.version, SELECT_VERSION);
        let saved = serde_json::to_string(&journal).unwrap();
        assert!(saved.contains(r#""version":9"#), "{saved}");
        // Alongside anything else a run records.
        let more = r#","keep":true,"only":["a"],"case_folders":["a"],"replace":{"moved":true}"#;
        let (journal, _) = Journal::load(&write_with(&dir, 9, more)).unwrap();
        assert_eq!(journal.version, SELECT_VERSION);

        // Older builds would resume it whole; a selection that removes the
        // archive, or that leaves the output folder, was never written.
        assert!(Journal::load(&write_with(&dir, 4, only)).is_err());
        assert!(Journal::load(&write_with(&dir, 8, only)).is_err());
        assert!(Journal::load(&write_with(&dir, 9, r#","keep":true"#)).is_err());
        assert!(Journal::load(&write_with(&dir, 9, r#","only":["a"]"#)).is_err());
        assert!(Journal::load(&write_with(&dir, 9, r#","keep":true,"only":[]"#)).is_err());
        assert!(Journal::load(&write_with(&dir, 9, r#","keep":true,"only":["../a"]"#)).is_err());
        assert!(Journal::load(&write_with(&dir, 9, r#","keep":true,"only":["/a"]"#)).is_err());
        assert!(Journal::load(&write_with(&dir, 9, r#","keep":true,"only":[""]"#)).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Saving damaged entries makes a journal version 10 whatever else the
    /// run does, so a build that would finish it without naming them refuses
    /// it, and no other journal may record a damaged entry.
    #[test]
    fn saving_damaged_entries_is_version_10_and_only_that_is() {
        let dir =
            std::env::temp_dir().join(format!("hatchzip-journal-damaged-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let entry = r#"{"path":"docs/a.txt","size":10,"saved":4,"why":"decode"}"#;
        let skips = format!(r#","skip_damaged":true,"damaged":[{entry}]"#);
        let (journal, _) = Journal::load(&write_with(&dir, DAMAGED_VERSION, &skips)).unwrap();
        assert_eq!(journal.version, DAMAGED_VERSION);
        assert_eq!(
            journal.damaged,
            [DamagedEntry {
                path: PathBuf::from("docs/a.txt"),
                size: 10,
                saved: 4,
                why: Damage::Decode,
                reread_from: 0,
                parts: Vec::new(),
            }]
        );
        let saved = serde_json::to_string(&journal).unwrap();
        let version = format!(r#""version":{DAMAGED_VERSION}"#);
        assert!(saved.contains(&version), "{saved}");
        assert!(saved.contains(r#""why":"decode""#), "{saved}");
        assert!(!saved.contains("reread_from"), "{saved}");
        // Where the second decoding of a streamed entry began is kept.
        let streamed = r#","skip_damaged":true,"damaged":[
            {"path":"a","size":9,"saved":6,"why":"checksum","reread_from":4}]"#;
        let (journal, _) = Journal::load(&write_with(&dir, DAMAGED_VERSION, streamed)).unwrap();
        assert_eq!(journal.damaged[0].reread_from, 4);
        assert!(
            serde_json::to_string(&journal)
                .unwrap()
                .contains(r#""reread_from":4"#)
        );

        // Alongside a kept archive, a selection and names that differ in case.
        let more = r#","skip_damaged":true,"keep":true,"only":["a"],"case_folders":["a"]"#;
        let (journal, _) = Journal::load(&write_with(&dir, DAMAGED_VERSION, more)).unwrap();
        assert_eq!(journal.version, DAMAGED_VERSION);
        assert!(journal.keep && journal.damaged.is_empty());

        // Every earlier journal still reads as it did, at its own version.
        let (mut journal, _) = Journal::load(&write(&dir, VERSION)).unwrap();
        assert!(!journal.skip_damaged);
        let saved = serde_json::to_string(&journal).unwrap();
        assert!(!saved.contains(r#""skip_damaged""#) && !saved.contains(r#""damaged":"#));
        assert!(
            saved.contains(&format!(r#""version":{VERSION}"#)),
            "{saved}"
        );
        // Allowing it is what moves a journal to version 10.
        let paths = Paths::for_archive(&dir.join("game.zip"));
        journal.allow_damaged(&paths).unwrap();
        let (journal, _) = Journal::load(&paths).unwrap();
        assert!(journal.skip_damaged);
        assert_eq!(journal.version, DAMAGED_VERSION);

        assert!(Journal::load(&write(&dir, DAMAGED_VERSION)).is_err());
        assert!(Journal::load(&write_with(&dir, VERSION, r#","skip_damaged":true"#)).is_err());
        assert!(
            Journal::load(&write_with(
                &dir,
                SELECT_VERSION,
                &format!(r#","keep":true,"only":["a"]{skips}"#)
            ))
            .is_err()
        );
        let recorded = format!(r#","damaged":[{entry}]"#);
        assert!(Journal::load(&write_with(&dir, VERSION, &recorded)).is_err());
        // Never while replacing files, never a selection that cuts the
        // archive, and never a path outside the output folder.
        let replacing = r#","skip_damaged":true,"replace":{"moved":true}"#;
        assert!(Journal::load(&write_with(&dir, DAMAGED_VERSION, replacing)).is_err());
        let cutting = r#","skip_damaged":true,"only":["a"]"#;
        assert!(Journal::load(&write_with(&dir, DAMAGED_VERSION, cutting)).is_err());
        let outside =
            r#","skip_damaged":true,"damaged":[{"path":"../a","size":1,"saved":0,"why":"decode"}]"#;
        assert!(Journal::load(&write_with(&dir, DAMAGED_VERSION, outside)).is_err());
        // Never more saved than the entry holds, or decoded again from past
        // what was saved.
        for sizes in [
            r#""size":1,"saved":2"#,
            r#""size":9,"saved":4,"reread_from":5"#,
        ] {
            let wrong = format!(
                r#","skip_damaged":true,"damaged":[{{"path":"a",{sizes},"why":"decode"}}]"#
            );
            assert!(Journal::load(&write_with(&dir, DAMAGED_VERSION, &wrong)).is_err());
        }
        // A RAR archive like any other: read, and allowed on one. Which RAR
        // archives may go past damage is the engine's to refuse, before a
        // journal is written (`Job::skip_refusal`).
        let rar = write_with(&dir, DAMAGED_VERSION, r#","skip_damaged":true"#);
        let json = fs::read_to_string(&rar.journal).unwrap();
        assert!(Journal::load(&rar).is_ok());
        fs::write(
            &rar.journal,
            json.replace(r#""format":"zip""#, r#""format":"rar""#),
        )
        .unwrap();
        let loaded = Journal::load(&rar);
        assert!(loaded.is_ok(), "{:?}", loaded.err());
        let (journal, _) = loaded.unwrap();
        assert!(journal.skip_damaged && journal.format == crate::archive::RAR);
        let (mut journal, _) = Journal::load(&write(&dir, VERSION)).unwrap();
        journal.format = crate::archive::RAR.to_string();
        assert!(journal.allow_damaged(&paths).is_ok());
        assert!(journal.skip_damaged);
        assert_eq!(journal.version, DAMAGED_VERSION);
        // Nor one that replaces files.
        let (mut journal, _) = Journal::load(&write_with(
            &dir,
            REPLACE_VERSION,
            r#","replace":{"moved":true}"#,
        ))
        .unwrap();
        assert!(journal.allow_damaged(&paths).is_err());
        assert!(!journal.skip_damaged);

        fs::remove_dir_all(&dir).unwrap();
    }

    /// A run started by the previous release resumes; one started by a
    /// release that knows more is refused before anything is touched.
    #[test]
    fn reads_version_2_and_refuses_newer_journals() {
        let dir = std::env::temp_dir().join(format!("hatchzip-journal-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let (journal, _) = Journal::load(&write(&dir, 2)).unwrap();
        assert_eq!(journal.resume, None);
        assert_eq!(journal.version, VERSION);

        let err = Journal::load(&write(&dir, LEAVE_RAR_VERSION + 1))
            .err()
            .unwrap();
        assert!(format!("{err:#}").contains("newer HatchZip"), "{err:#}");
        // The 7z point version is only ever written with a 7z point, the
        // inside point versions only with a point inside an xz block, and the
        // renamed version only with renamed entries.
        for version in [
            SEVENZ_POINT_VERSION,
            INSIDE_POINT_VERSION,
            LEAVE_INSIDE_VERSION,
            EXPLICIT_NAMES_VERSION,
            RENAMED_VERSION,
            RAR_REFERENCE_VERSION,
            SKIP_OUTPUTS_VERSION,
            RAR_POINT_VERSION,
            LEAVE_RAR_VERSION,
        ] {
            let err = Journal::load(&write(&dir, version)).err().unwrap();
            assert!(format!("{err:#}").contains("is damaged"), "{err:#}");
        }
        let err = Journal::load(&write(&dir, 1)).err().unwrap();
        assert!(format!("{err:#}").contains("older HatchZip"), "{err:#}");

        fs::remove_dir_all(&dir).unwrap();
    }

    /// A non-empty `renamed` list writes version 20 (except when
    /// `leave_archive` keeps 16/18), while an empty one stays at version 3.
    /// Pre-existing earlier journals that already recorded `renamed` still
    /// load cleanly and upgrade to version 20 on save.
    #[test]
    fn renamed_entries_write_version_20_and_preserve_compatibility() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let renamed = r#","renamed":[["videos grandes ","videos grandes_"]]"#;

        // Without `renamed`, version stays at 3.
        let plain_paths = write(dir, VERSION);
        let (plain, _) = Journal::load(&plain_paths).unwrap();
        assert_eq!(plain.version, VERSION);
        assert!(plain.renamed.is_empty());

        // With `renamed`, version 20 loads with every combination of other
        // fields and stays at version 20 when saved.
        for extra in [
            "",
            r#","keep":true"#,
            r#","replace":{"moved":true}"#,
            r#","folders":{"count":1,"crc":0}"#,
            r#","keep":true,"only":["videos grandes_"]"#,
            r#","skip_damaged":true"#,
            r#","names":"cp932""#,
            r#","names":"cp437","names_explicit":true"#,
        ] {
            let fields = format!("{renamed}{extra}");
            let paths = write_with(dir, RENAMED_VERSION, &fields);
            let (mut journal, _) =
                Journal::load(&paths).unwrap_or_else(|e| panic!("{fields}: {e}"));
            assert_eq!(journal.version, RENAMED_VERSION, "{fields}");
            assert_eq!(journal.renamed.len(), 1, "{fields}");
            journal.save(&paths).unwrap();
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
            assert_eq!(saved["version"], RENAMED_VERSION, "{fields}");
            if !journal.skip_damaged && journal.replace.is_none() {
                journal.allow_damaged(&paths).unwrap();
                assert_eq!(Journal::load(&paths).unwrap().0.version, RENAMED_VERSION);
            }
        }

        // A renamed 7z or xz run with a resume point stays at version 20 so
        // older builds that know 15/17 still refuse it.
        let sevenz_point = r#","resume":{"unit":0,"written":0,"bit":0,"crc":0,"stream":{"kind":"7z","member_start":false,"member_crc":0,"member_len":0,"window":"","tar_pos":0,"at":"boundary"}}"#;
        let paths = write_with(dir, RENAMED_VERSION, &format!("{renamed}{sevenz_point}"));
        let text = fs::read_to_string(&paths.journal).unwrap();
        fs::write(
            &paths.journal,
            text.replace(r#""format":"zip""#, r#""format":"7z""#),
        )
        .unwrap();
        let (journal, _) = Journal::load(&paths).unwrap();
        assert!(journal.sevenz_point());
        journal.save(&paths).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
        assert_eq!(saved["version"], RENAMED_VERSION);

        // `leave_archive` with `renamed` keeps version 16 on disk.
        let leaving = format!(r#","leave_archive":true{renamed}"#);
        let paths = write_with(dir, LEAVE_ARCHIVE_VERSION, &leaving);
        let (journal, _) = Journal::load(&paths).unwrap();
        assert!(journal.leave_archive);
        assert_eq!(journal.version, RENAMED_VERSION);
        journal.save(&paths).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths.journal).unwrap()).unwrap();
        assert_eq!(saved["version"], LEAVE_ARCHIVE_VERSION);

        // Pre-existing earlier Android journals that recorded `renamed` at
        // version 3 still load cleanly.
        let legacy = write_with(dir, VERSION, renamed);
        let (journal, _) = Journal::load(&legacy).unwrap();
        assert_eq!(journal.renamed.len(), 1);
        assert_eq!(journal.version, RENAMED_VERSION);

        // Version 20 without `renamed`, or with invalid field combinations, is refused.
        for bad in [
            write(dir, RENAMED_VERSION),
            write_with(
                dir,
                RENAMED_VERSION,
                &format!(r#"{renamed},"names":"cp437""#),
            ),
            write_with(
                dir,
                RENAMED_VERSION,
                &format!(r#"{renamed},"names_explicit":true"#),
            ),
            write_with(dir, RENAMED_VERSION, &format!(r#"{renamed},"only":["a"]"#)),
        ] {
            assert!(Journal::load(&bad).is_err());
        }
    }
}
