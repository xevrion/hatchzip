use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use hatchzip_core::archive::{BlockRestarts, Item, Kind, Restarts, Unmapped};
use hatchzip_core::extracted::{Outcome, Report, Why};
use hatchzip_core::journal::{Damage, DamagedEntry};
use hatchzip_core::shown_path;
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nested_skip: Option<String>,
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
    Unknown,
    File,
    Directory,
    Symlink,
    HardLink,
}

impl ListEntry {
    pub fn from_item(item: &Item, encrypted: bool) -> Self {
        let (kind, hard_link_target) = match &item.kind {
            Kind::File | Kind::FileCopy(_) => (EntryKind::File, None),
            Kind::Dir => (EntryKind::Directory, None),
            Kind::Symlink => (EntryKind::Symlink, None),
            Kind::HardLink(target) => (EntryKind::HardLink, Some(member_path(target))),
        };

        Self {
            depth: None,
            nested_skip: None,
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
    /// For a split set, the file names of the parts the entry's data lay
    /// in: one when the damage is pinned to that part, several when the
    /// data reached across them and which holds the damage cannot be told.
    /// Empty for an archive in one file.
    pub parts: Vec<String>,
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
            parts: d.parts.clone(),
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
    /// Whether that spacing is an upper bound from the archive's header
    /// rather than a measure: a BCJ2 block's. `null` with the spacing.
    pub max_restart_spacing_estimated: Option<bool>,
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
            Restarts::Mapped {
                points,
                widest,
                estimated,
            } => (
                Some(points),
                Some(block.unpacked),
                Some((widest, estimated)),
            ),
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
            max_restart_spacing_bytes: spacing.map(|(widest, _)| widest),
            max_restart_spacing_estimated: spacing.map(|(_, estimated)| estimated),
            no_restart_points_reason: NoRestartPoints::of(&block.restarts),
        }
    }
}

/// Shared by check and the planned progress event.
#[derive(Serialize)]
#[cfg_attr(test, derive(Default))]
pub struct Fit {
    pub output_bytes: u64,
    pub available_bytes: u64,
    pub available_after_bytes: Option<u64>,
    pub freed_bytes: u64,
    pub reserved_bytes: u64,
    pub peak_bytes: u64,
    pub shortfall_bytes: u64,
    pub verdict: &'static str,
    pub in_place_refusal_reason: Option<String>,
}

impl Fit {
    pub fn new(
        plan: &hatchzip_core::session::SpacePlan,
        total: u64,
        refusal: Option<String>,
    ) -> Self {
        Self {
            output_bytes: total,
            available_bytes: plan.free,
            available_after_bytes: plan.fits.then_some(plan.free_after),
            freed_bytes: plan.freed,
            reserved_bytes: plan.keep_free,
            peak_bytes: plan.needed,
            shortfall_bytes: plan.shortfall(),
            verdict: if !plan.fits {
                "does_not_fit"
            } else if plan.keep_archive {
                "fits_with_copy"
            } else {
                "fits_in_place"
            },
            in_place_refusal_reason: refusal,
        }
    }
}

#[derive(Serialize)]
pub struct CheckSpacePlan {
    pub fit: Fit,
    pub needed_bytes: u64,
    pub in_place_needed_bytes: Option<u64>,
    pub archive_kept_needed_bytes: Option<u64>,
    pub archive_shared_bytes: u64,
    pub available_bytes: u64,
    pub reserved_bytes: u64,
    pub fits_in_place: Option<bool>,
    pub fits_with_archive_kept: Option<bool>,
    pub in_place_refusal_reason: Option<String>,
}

/// One archive as `cleanup --json` reports it.
#[derive(Serialize)]
pub struct CleanupArchive {
    pub archive_path: String,
    pub format: Option<String>,
    pub archive_size_bytes: u64,
    pub entry_count: Option<usize>,
    pub status: CleanupStatus,
    /// Whether removing the archive would lose nothing: everything in it
    /// was compared with files that stay.
    pub removable: bool,
    /// For an identical archive that is not removable: the archive that can
    /// go instead.
    pub kept_for: Option<String>,
    pub extracted_to: Option<String>,
    /// Whether the contents were compared. Otherwise the counts go by name,
    /// kind and size.
    pub contents_compared: bool,
    pub entries_matched: usize,
    pub entries_different: usize,
    pub entries_missing: usize,
    pub mac_metadata_entries: usize,
    pub reason: Option<SkipReason>,
    pub message: Option<String>,
}

#[derive(Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum CleanupStatus {
    Identical,
    MacMetadata,
    Different,
    NotExtracted,
    Skipped,
}

#[derive(Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    Placeholder,
    InProgress,
    Recent,
    Link,
    HardLinked,
    Encrypted,
    WrongPassword,
    Damaged,
    Unlisted,
    Attributes,
    SameName,
    Empty,
    Changed,
    Unreadable,
}

impl From<Why> for SkipReason {
    fn from(why: Why) -> Self {
        match why {
            Why::Placeholder => Self::Placeholder,
            Why::InProgress => Self::InProgress,
            Why::Recent => Self::Recent,
            Why::Link => Self::Link,
            Why::HardLinked => Self::HardLinked,
            Why::Encrypted => Self::Encrypted,
            Why::WrongPassword => Self::WrongPassword,
            Why::Damaged => Self::Damaged,
            Why::Unlisted => Self::Unlisted,
            Why::Attributes => Self::Attributes,
            Why::SameName => Self::SameName,
            Why::Empty => Self::Empty,
            Why::Changed => Self::Changed,
            Why::Unreadable => Self::Unreadable,
        }
    }
}

impl From<&Report> for CleanupArchive {
    fn from(r: &Report) -> Self {
        let path = |p: &Path| shown_path(p);
        let (status, reason) = match r.outcome {
            Outcome::Identical => (CleanupStatus::Identical, None),
            Outcome::MacMetadata => (CleanupStatus::MacMetadata, None),
            Outcome::Different => (CleanupStatus::Different, None),
            Outcome::NotExtracted => (CleanupStatus::NotExtracted, None),
            Outcome::Skipped(why) => (CleanupStatus::Skipped, Some(why.into())),
        };
        let tally = r.tally.clone().unwrap_or_default();
        Self {
            archive_path: path(&r.archive),
            format: r.format.map(str::to_string),
            archive_size_bytes: r.size,
            entry_count: r.entries,
            status,
            removable: r.removable(),
            kept_for: r.kept_for.as_deref().map(path),
            extracted_to: r.tally.as_ref().map(|t| path(&t.root)),
            contents_compared: tally.compared,
            entries_matched: tally.matched,
            entries_different: tally.different,
            entries_missing: tally.missing,
            mac_metadata_entries: tally.mac,
            reason,
            message: r.detail.clone(),
        }
    }
}

pub fn archive_path(path: &Path) -> String {
    hatchzip_core::archive::storage::first_volume(path)
        .to_string_lossy()
        .into_owned()
}

pub fn member_path(path: &Path) -> String {
    // Only Windows separates folders with `\`. Elsewhere it is part of a name.
    path.to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/")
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
    use super::*;
    use serde_json::{Value, json};
    use std::path::PathBuf;
    use std::time::Duration;

    fn item(path: &str, kind: Kind) -> Item {
        Item {
            path: PathBuf::from(path),
            size: 4096,
            kind,
            mode: None,
            mtime: None,
        }
    }

    fn to_json(value: &impl Serialize) -> Value {
        serde_json::to_value(value).unwrap()
    }

    fn keys(value: &Value) -> Vec<String> {
        value.as_object().unwrap().keys().cloned().collect()
    }

    #[test]
    fn list_entry_carries_mode_mtime_and_encryption() {
        let mut file = item("dir/readme.txt", Kind::File);
        file.mode = Some(0o100644);
        file.mtime = Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        assert_eq!(
            to_json(&ListEntry::from_item(&file, true)),
            json!({
                "path": "dir/readme.txt",
                "kind": "file",
                "size_bytes": 4096,
                "mode": 33188,
                "modified_at": "2023-11-14T22:13:20Z",
                "encrypted": true,
                "hard_link_target": null,
            })
        );

        let bare = to_json(&ListEntry::from_item(&item("a", Kind::File), false));
        assert_eq!(bare["mode"], Value::Null);
        assert_eq!(bare["modified_at"], Value::Null);
        assert_eq!(bare["encrypted"], false);
    }

    #[test]
    fn list_entry_names_every_kind() {
        let cases = [
            (Kind::File, "file", Value::Null),
            (Kind::Dir, "directory", Value::Null),
            (Kind::Symlink, "symlink", Value::Null),
            (
                Kind::HardLink(Path::new("dir").join("target")),
                "hard_link",
                json!("dir/target"),
            ),
        ];
        for (kind, name, target) in cases {
            let entry = to_json(&ListEntry::from_item(&item("x", kind), false));
            assert_eq!(entry["kind"], name);
            assert_eq!(entry["hard_link_target"], target);
        }
    }

    #[test]
    fn damaged_entry_names_its_saved_file_only_when_bytes_were_saved() {
        let mut entry = DamagedEntry {
            path: Path::new("dir").join("big.bin"),
            size: 1000,
            saved: 600,
            why: Damage::Decode,
            reread_from: 512,
            parts: Vec::new(),
        };
        assert_eq!(
            to_json(&DamagedJson::from(&entry)),
            json!({
                "path": "dir/big.bin",
                "size_bytes": 1000,
                "saved_bytes": 600,
                "saved_path": "dir/big.bin.damaged",
                "reason": "decode",
                "reread_from_byte": 512,
                "parts": [],
            })
        );

        entry.saved = 0;
        entry.why = Damage::AfterDamage;
        entry.reread_from = 0;
        let nothing = to_json(&DamagedJson::from(&entry));
        assert_eq!(nothing["saved_path"], Value::Null);
        assert_eq!(nothing["reason"], "after_damage");
        // The journal leaves a zero out; the JSON always has the field.
        assert_eq!(nothing["reread_from_byte"], 0);

        entry.parts = vec!["a.7z.006".into(), "a.7z.007".into()];
        assert_eq!(
            to_json(&DamagedJson::from(&entry))["parts"],
            json!(["a.7z.006", "a.7z.007"])
        );

        entry.why = Damage::Checksum;
        assert_eq!(to_json(&DamagedJson::from(&entry))["reason"], "checksum");
    }

    fn block(restarts: Restarts) -> Value {
        to_json(&CheckSolidBlock::from(&BlockRestarts {
            packed: 300,
            unpacked: 1000,
            method: "LZMA2".into(),
            restarts,
        }))
    }

    #[test]
    fn solid_block_reports_restart_points_by_how_far_the_search_got() {
        assert_eq!(
            block(Restarts::Mapped {
                points: 3,
                widest: 400,
                estimated: false,
            }),
            json!({
                "packed_size_bytes": 300,
                "uncompressed_size_bytes": 1000,
                "method": "LZMA2",
                "restart_points": 3,
                "restart_points_complete": true,
                "searched_uncompressed_size_bytes": 1000,
                "max_restart_spacing_bytes": 400,
                "max_restart_spacing_estimated": false,
                "no_restart_points_reason": null,
            })
        );

        let none = block(Restarts::Mapped {
            points: 0,
            widest: 1000,
            estimated: false,
        });
        assert_eq!(none["max_restart_spacing_estimated"], Value::Null);
        assert_eq!(none["restart_points"], 0);
        assert_eq!(none["restart_points_complete"], true);
        assert_eq!(none["searched_uncompressed_size_bytes"], 1000);
        assert_eq!(none["max_restart_spacing_bytes"], Value::Null);
        assert_eq!(none["no_restart_points_reason"], "no_dictionary_resets");

        // A search cut short gives no spacing: the widest gap may lie in
        // the part it never reached.
        let partial = block(Restarts::Partial {
            points: 2,
            output: 600,
        });
        assert_eq!(partial["restart_points"], 2);
        assert_eq!(partial["restart_points_complete"], false);
        assert_eq!(partial["searched_uncompressed_size_bytes"], 600);
        assert_eq!(partial["max_restart_spacing_bytes"], Value::Null);
        assert_eq!(partial["no_restart_points_reason"], Value::Null);

        let timed_out = block(Restarts::Partial {
            points: 0,
            output: 0,
        });
        assert_eq!(timed_out["restart_points"], 0);
        assert_eq!(timed_out["restart_points_complete"], false);
        assert_eq!(timed_out["searched_uncompressed_size_bytes"], 0);
        assert_eq!(timed_out["no_restart_points_reason"], "time_limit");
    }

    #[test]
    fn solid_block_not_searched_has_null_points_and_a_reason() {
        let cases = [
            (Unmapped::Lzma, "lzma"),
            (Unmapped::Filter, "filter"),
            (Unmapped::Bcj2, "bcj2"),
            (Unmapped::Encrypted, "encrypted"),
            (Unmapped::OtherMethod, "other_method"),
            (Unmapped::Invalid, "invalid_chunks"),
            (Unmapped::TooLong, "too_many_chunks"),
            (Unmapped::Unreadable, "read_error"),
        ];
        for (why, reason) in cases {
            let value = block(Restarts::Unmapped(why));
            assert_eq!(value["restart_points"], Value::Null);
            assert_eq!(value["restart_points_complete"], Value::Null);
            assert_eq!(value["searched_uncompressed_size_bytes"], Value::Null);
            assert_eq!(value["max_restart_spacing_bytes"], Value::Null);
            assert_eq!(value["no_restart_points_reason"], reason);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_backslash_in_a_unix_name_is_kept() {
        let name = r"system/dev-disk-by\x2duuid.swap";
        assert_eq!(member_path(Path::new(name)), name);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_names_become_replacement_characters() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let path = |bytes: &[u8]| PathBuf::from(OsStr::from_bytes(bytes));
        assert_eq!(
            member_path(&path(b"dir/caf\xe9.txt")),
            "dir/caf\u{FFFD}.txt"
        );
        assert_eq!(archive_path(&path(b"g\xffme.zip")), "g\u{FFFD}me.zip");
        assert_eq!(
            archive_path(&path(b"d\xff/game.7z.002")),
            "d\u{FFFD}/game.7z.001"
        );

        let mut link = item("x", Kind::HardLink(path(b"t\xfe")));
        link.path = path(b"l\xfe");
        let entry = ListEntry::from_item(&link, false);
        assert_eq!(entry.path, "l\u{FFFD}");
        assert_eq!(entry.hard_link_target.as_deref(), Some("t\u{FFFD}"));

        let damaged = DamagedJson::from(&DamagedEntry {
            path: path(b"b\xff"),
            size: 2,
            saved: 1,
            why: Damage::Decode,
            reread_from: 0,
            parts: Vec::new(),
        });
        assert_eq!(damaged.path, "b\u{FFFD}");
        assert_eq!(damaged.saved_path.as_deref(), Some("b\u{FFFD}.damaged"));
    }

    /// The field names of each table in README's JSON section.
    fn readme_tables() -> Vec<Vec<String>> {
        let readme = include_str!("../../../README.md");
        let section = readme
            .split("### Machine-readable output (JSON)")
            .nth(1)
            .unwrap();
        let section = section.split("\n## ").next().unwrap();
        let mut tables = Vec::new();
        let mut current: Option<Vec<String>> = None;
        for line in section.lines() {
            if line.starts_with("| Field |") {
                current = Some(Vec::new());
            } else if let Some(fields) = current.as_mut() {
                if let Some(rest) = line.strip_prefix("| `") {
                    fields.push(rest.split('`').next().unwrap().to_owned());
                } else if !line.starts_with("|---") {
                    tables.push(current.take().unwrap());
                }
            }
        }
        tables.extend(current);
        tables
    }

    #[test]
    fn field_names_match_the_readme() {
        // serde_json sorts an object's keys, so compare sorted names.
        let mut tables = readme_tables();
        tables.iter_mut().for_each(|t| t.sort());
        let metadata = ArchiveMetadata {
            archive_path: "a.zip".into(),
            state: Some(ArchiveState::Fresh),
            format: None,
            archive_size_bytes: None,
            entry_count: None,
            remaining_uncompressed_size_bytes: None,
        };
        let entry = ListEntry::from_item(&item("a", Kind::File), false);
        let plan = CheckSpacePlan {
            fit: Fit::default(),
            needed_bytes: 0,
            in_place_needed_bytes: None,
            archive_kept_needed_bytes: None,
            archive_shared_bytes: 0,
            available_bytes: 0,
            reserved_bytes: 0,
            fits_in_place: None,
            fits_with_archive_kept: None,
            in_place_refusal_reason: None,
        };
        let solid = block(Restarts::Unmapped(Unmapped::Lzma));
        let cleanup = CleanupArchive {
            archive_path: "a.zip".into(),
            format: None,
            archive_size_bytes: 0,
            entry_count: None,
            status: CleanupStatus::NotExtracted,
            removable: false,
            kept_for: None,
            extracted_to: None,
            contents_compared: false,
            entries_matched: 0,
            entries_different: 0,
            entries_missing: 0,
            mac_metadata_entries: 0,
            reason: None,
            message: None,
        };
        assert_eq!(
            tables,
            vec![
                keys(&to_json(&metadata)),
                keys(&to_json(&entry)),
                keys(&to_json(&plan)),
                keys(&solid),
                keys(&to_json(&cleanup)),
            ]
        );

        // The damaged entries' fields are named in a sentence, not a table.
        let readme = include_str!("../../../README.md");
        let damaged = DamagedJson::from(&DamagedEntry {
            path: "a".into(),
            size: 0,
            saved: 0,
            why: Damage::Checksum,
            reread_from: 0,
            parts: Vec::new(),
        });
        let sentence = readme
            .lines()
            .find(|l| l.contains("has a `damaged_entries` list"))
            .unwrap();
        for key in keys(&to_json(&damaged)) {
            assert!(sentence.contains(&format!("`{key}`")), "{key}");
        }

        // The envelope and the per-archive lists.
        let document = to_json(&JsonDocument::new(vec![ListArchive {
            archive: metadata,
            entries: None,
            error: None,
        }]));
        assert_eq!(keys(&document), ["archives", "version"]);
        assert_eq!(document["version"], 1);
        let check = to_json(&CheckArchive {
            archive: ArchiveMetadata {
                archive_path: "a.zip".into(),
                state: Some(ArchiveState::Resuming),
                format: None,
                archive_size_bytes: None,
                entry_count: None,
                remaining_uncompressed_size_bytes: None,
            },
            space_plan: None,
            solid_blocks: None,
            damaged_entries: None,
            error: None,
        });
        assert_eq!(check["state"], "resuming");
        for key in [
            "space_plan",
            "solid_blocks",
            "damaged_entries",
            "error",
            "archive_path",
        ] {
            assert!(check.get(key).is_some(), "{key}");
            assert!(readme.contains(&format!("`{key}`")), "{key}");
        }
    }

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
