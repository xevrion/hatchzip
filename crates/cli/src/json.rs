use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use hatchzip_core::archive::{BlockRestarts, Item, Kind, Restarts, Unmapped};
use hatchzip_core::journal::{Damage, DamagedEntry};
use serde::Serialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

pub const VERSION: u8 = 1;

#[derive(Serialize)]
pub struct JsonDocument<T> {
    pub version: u8,
    pub archives: Vec<T>,
}

impl<T> JsonDocument<T> {
    pub fn new(archives: Vec<T>) -> Self {
        Self {
            version: VERSION,
            archives,
        }
    }
}

#[derive(Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveState {
    Fresh,
    Resuming,
}

#[derive(Serialize)]
pub struct ArchiveMetadata {
    pub archive_path: String,
    pub state: Option<ArchiveState>,
    pub format: Option<String>,
    pub archive_size_bytes: Option<u64>,
    pub entry_count: Option<usize>,
    pub remaining_uncompressed_size_bytes: Option<u64>,
}

#[derive(Serialize)]
pub struct ListArchive {
    #[serde(flatten)]
    pub archive: ArchiveMetadata,
    pub entries: Option<Vec<ListEntry>>,
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct ListEntry {
    pub path: String,
    pub kind: EntryKind,
    pub size_bytes: u64,
    pub mode: Option<u32>,
    pub modified_at: Option<String>,
    pub encrypted: bool,
    pub hard_link_target: Option<String>,
}

#[derive(Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    File,
    Directory,
    Symlink,
    HardLink,
}

impl ListEntry {
    pub fn from_item(item: &Item, encrypted: bool) -> Self {
        let (kind, hard_link_target) = match &item.kind {
            Kind::File => (EntryKind::File, None),
            Kind::Dir => (EntryKind::Directory, None),
            Kind::Symlink => (EntryKind::Symlink, None),
            Kind::HardLink(target) => (EntryKind::HardLink, Some(member_path(target))),
        };

        Self {
            path: member_path(&item.path),
            kind,
            size_bytes: item.size,
            mode: item.mode,
            modified_at: item
                .mtime
                .as_ref()
                .and_then(|time| format_modified_at(*time)),
            encrypted,
            hard_link_target,
        }
    }
}

#[derive(Serialize)]
pub struct CheckArchive {
    #[serde(flatten)]
    pub archive: ArchiveMetadata,
    pub space_plan: Option<CheckSpacePlan>,
    /// The large solid blocks of a 7z archive: empty for an archive without
    /// one, `null` when the archive was not read or is kept, which is when
    /// the blocks are not looked at.
    pub solid_blocks: Option<Vec<CheckSolidBlock>>,
    /// For a partially extracted archive, the entries an earlier run with
    /// `--skip-damaged` went past: empty when there are none, `null` for an
    /// archive nothing was extracted from, or one that could not be read.
    pub damaged_entries: Option<Vec<DamagedJson>>,
    pub error: Option<String>,
}

/// An entry that was damaged in the archive and was not extracted whole.
#[derive(Serialize)]
pub struct DamagedJson {
    pub path: String,
    pub size_bytes: u64,
    /// How many bytes decoded and were saved. Zero when nothing was.
    pub saved_bytes: u64,
    /// Where they were saved, relative to the destination folder: the path
    /// plus `.damaged`. `null` when nothing was saved.
    pub saved_path: Option<String>,
    pub reason: Damage,
    /// An entry is decoded a second time before it is given up on. Zero
    /// when that covered the whole entry. Otherwise only the data from this
    /// byte of the entry on was decoded again: what came before was
    /// extracted from archive data that was already released.
    pub reread_from_byte: u64,
}

impl From<&DamagedEntry> for DamagedJson {
    fn from(d: &DamagedEntry) -> Self {
        Self {
            path: member_path(&d.path),
            size_bytes: d.size,
            saved_bytes: d.saved,
            saved_path: (d.saved > 0)
                .then(|| member_path(&hatchzip_core::engine::damaged_path(&d.path))),
            reason: d.why,
            reread_from_byte: d.reread_from,
        }
    }
}

/// What a solid block's data says about decoding it from the middle. It
/// describes the archive only: whether a block is streamed is decided by
/// the extraction, from a search of the whole block, whatever this says.
#[derive(Serialize)]
pub struct CheckSolidBlock {
    pub packed_size_bytes: u64,
    pub uncompressed_size_bytes: u64,
    pub method: String,
    /// `null` when the block was not searched. All the block has when
    /// `restart_points_complete` is true, and otherwise the ones in the
    /// part that was searched: the block may have more.
    pub restart_points: Option<u64>,
    /// Whether the search reached the block's end. `false` when it stopped
    /// at its time limit, `null` when the block was not searched.
    pub restart_points_complete: Option<bool>,
    /// How much of the block's output the search covered, counted from the
    /// block's start. `null` when the block was not searched.
    pub searched_uncompressed_size_bytes: Option<u64>,
    /// `null` unless there are restart points and the search reached the
    /// block's end: the widest gap may lie in a part that was not searched.
    pub max_restart_spacing_bytes: Option<u64>,
    pub no_restart_points_reason: Option<NoRestartPoints>,
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum NoRestartPoints {
    NoDictionaryResets,
    Lzma,
    Filter,
    Bcj2,
    Encrypted,
    OtherMethod,
    InvalidChunks,
    TooManyChunks,
    ReadError,
    /// The search stopped at its time limit before it found one.
    TimeLimit,
}

impl NoRestartPoints {
    pub fn of(restarts: &Restarts) -> Option<Self> {
        Some(match restarts {
            Restarts::Mapped { points: 0, .. } => Self::NoDictionaryResets,
            Restarts::Mapped { .. } => return None,
            Restarts::Partial { points: 0, .. } => Self::TimeLimit,
            Restarts::Partial { .. } => return None,
            Restarts::Unmapped(Unmapped::Lzma) => Self::Lzma,
            Restarts::Unmapped(Unmapped::Filter) => Self::Filter,
            Restarts::Unmapped(Unmapped::Bcj2) => Self::Bcj2,
            Restarts::Unmapped(Unmapped::Encrypted) => Self::Encrypted,
            Restarts::Unmapped(Unmapped::OtherMethod) => Self::OtherMethod,
            Restarts::Unmapped(Unmapped::Invalid) => Self::InvalidChunks,
            Restarts::Unmapped(Unmapped::TooLong) => Self::TooManyChunks,
            Restarts::Unmapped(Unmapped::Unreadable) => Self::ReadError,
        })
    }
}

impl From<&BlockRestarts> for CheckSolidBlock {
    fn from(block: &BlockRestarts) -> Self {
        let (points, searched, spacing) = match block.restarts {
            Restarts::Mapped { points: 0, .. } => (Some(0), Some(block.unpacked), None),
            Restarts::Mapped { points, widest } => {
                (Some(points), Some(block.unpacked), Some(widest))
            }
            Restarts::Partial { points, output } => (Some(points), Some(output), None),
            Restarts::Unmapped(_) => (None, None, None),
        };
        Self {
            packed_size_bytes: block.packed,
            uncompressed_size_bytes: block.unpacked,
            method: block.method.clone(),
            restart_points: points,
            restart_points_complete: points
                .map(|_| matches!(block.restarts, Restarts::Mapped { .. })),
            searched_uncompressed_size_bytes: searched,
            max_restart_spacing_bytes: spacing,
            no_restart_points_reason: NoRestartPoints::of(&block.restarts),
        }
    }
}

#[derive(Serialize)]
pub struct CheckSpacePlan {
    pub needed_bytes: u64,
    pub available_bytes: u64,
    pub reserved_bytes: u64,
    pub fits_in_place: Option<bool>,
    pub fits_with_archive_kept: Option<bool>,
    pub in_place_refusal_reason: Option<String>,
}

pub fn archive_path(path: &Path) -> String {
    hatchzip_core::archive::storage::first_volume(path)
        .to_string_lossy()
        .into_owned()
}

pub fn member_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn format_modified_at(value: SystemTime) -> Option<String> {
    let (seconds, nanoseconds) = match value.duration_since(UNIX_EPOCH) {
        Ok(duration) => (
            i64::try_from(duration.as_secs()).ok()?,
            duration.subsec_nanos(),
        ),
        Err(error) => {
            let duration = error.duration();
            let seconds = i64::try_from(duration.as_secs()).ok()?;

            if duration.subsec_nanos() == 0 {
                (seconds.checked_neg()?, 0)
            } else {
                (
                    seconds.checked_neg()?.checked_sub(1)?,
                    1_000_000_000 - duration.subsec_nanos(),
                )
            }
        }
    };

    OffsetDateTime::from_unix_timestamp(seconds)
        .ok()?
        .replace_nanosecond(nanoseconds)
        .ok()?
        .format(&Rfc3339)
        .ok()
}

#[cfg(test)]
mod tests {
    use super::format_modified_at;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn modified_at_preserves_subsecond_precision_on_both_sides_of_epoch() {
        assert_eq!(
            format_modified_at(UNIX_EPOCH + Duration::new(1, 250_000_000)).as_deref(),
            Some("1970-01-01T00:00:01.25Z")
        );

        assert_eq!(
            format_modified_at(UNIX_EPOCH - Duration::new(1, 250_000_000)).as_deref(),
            Some("1969-12-31T23:59:58.75Z")
        );
    }
}
