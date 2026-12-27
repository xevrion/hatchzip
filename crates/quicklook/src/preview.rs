//! What the preview shows about one archive, worked out from the archive
//! alone. Quick Look runs the extension in a sandbox that may read the
//! previewed file and look at the names next to it, but not read them, so
//! everything here comes from the open file and the archive's own index.
//!
//! The archive is opened read-only and by its path, as `hatchzip check`
//! opens it, so the plan is the one `check` prints: no lock, no progress
//! file, nothing written anywhere.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hatchzip_core::archive::storage::{self, Budget, Reads};
use hatchzip_core::archive::{Kind, OverBudget, PasswordNeeded, WrongPassword};
use hatchzip_core::engine::Job;
use hatchzip_core::journal::Paths;
use hatchzip_core::session::{self, Output, Refused, State};

/// Opening a compressed tar, or one compressed file, decodes all of it to
/// list it and to measure what the extraction needs. A preview is expected
/// at once, so past this size the page says to open the app instead.
pub const STREAM_LIMIT: u64 = 512 << 20;

/// What a small stream may decode to, which [`STREAM_LIMIT`] can't bound: a
/// few MB of xz can hold a million empty entries, or terabytes of zeros.
/// The core stops listing it past any of these, and the page says to open
/// the app instead.
pub const BUDGET_ENTRIES: usize = 100_000;
pub const BUDGET_DECODED: u64 = 4 << 30;
pub const BUDGET_TIME: Duration = Duration::from_secs(10);

/// What the page says about an archive.
#[derive(Debug)]
pub enum Preview {
    Listed(Box<Listed>),
    /// An earlier extraction stopped part way: the archive alone is no
    /// longer the whole story, and the journal next to it can't be read here.
    PartlyExtracted,
    /// One part of a split set; the others can't be read here.
    SplitPart,
    /// The names themselves are encrypted, so nothing can be listed without
    /// the password.
    NamesEncrypted,
    /// A compressed stream larger than [`STREAM_LIMIT`], or an archive that
    /// holds more than [`BUDGET_ENTRIES`] or decodes past the budget.
    TooLarge,
    /// The archive is fine, but extracting it next to itself is refused,
    /// such as for a link in the way or a path too long.
    Refused,
    Unreadable,
}

#[derive(Debug)]
pub struct Listed {
    pub tree: Folder,
    pub entries: usize,
    /// Every entry's size once extracted.
    pub size: u64,
    /// Some entry needs the password to be extracted.
    pub encrypted: bool,
    /// HatchZip would refuse to extract it at all.
    pub refused: bool,
    /// `None` when the plan could not be made, such as for an archive that
    /// is refused.
    pub space: Option<Space>,
}

/// The space plan for extracting into the folder next to the archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    pub needed: u64,
    pub free: u64,
    pub fits: bool,
    /// The archive can only be extracted while it is kept, such as a solid
    /// RAR, so `needed` is for keeping it.
    pub kept: bool,
    /// Keeping the archive would fit too.
    pub keeping_fits: bool,
}

#[derive(Debug, Default)]
pub struct Folder {
    /// Everything inside, extracted.
    pub size: u64,
    pub folders: BTreeMap<String, Folder>,
    pub files: Vec<Entry>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub size: u64,
    pub link: bool,
}

impl Folder {
    fn add(&mut self, parts: &[String], size: u64, kind: &Kind) {
        self.size = self.size.saturating_add(size);
        match parts {
            [] => {}
            [name] if matches!(kind, Kind::Dir) => {
                self.folders.entry(name.clone()).or_default();
            }
            [name] => self.files.push(Entry {
                name: name.clone(),
                size,
                link: matches!(kind, Kind::Symlink | Kind::HardLink(_)),
            }),
            [folder, rest @ ..] => self
                .folders
                .entry(folder.clone())
                .or_default()
                .add(rest, size, kind),
        }
    }

    /// Files by name, ignoring case.
    fn sort(&mut self) {
        self.files.sort_by_cached_key(|a| sort_key(&a.name));
        for f in self.folders.values_mut() {
            f.sort();
        }
    }
}

pub fn sort_key(name: &str) -> (String, String) {
    (name.to_lowercase(), name.to_string())
}

/// The preview of the archive at `path`, open as `file`.
pub fn preview(file: &File, path: &Path) -> Preview {
    preview_within(
        file,
        path,
        Budget {
            entries: BUDGET_ENTRIES,
            decoded: BUDGET_DECODED,
            until: Some(Instant::now() + BUDGET_TIME),
        },
    )
}

fn preview_within(file: &File, path: &Path, budget: Budget) -> Preview {
    if Paths::for_archive(path).any_exist() {
        return Preview::PartlyExtracted;
    }
    if is_split_part(path) {
        return Preview::SplitPart;
    }
    if is_stream(file, path) && file.metadata().is_ok_and(|m| m.len() > STREAM_LIMIT) {
        return Preview::TooLarge;
    }
    let reads = Arc::new(Reads::default());
    reads.set_budget(budget);
    let opened = session::locate(path).and_then(|(primary, paths)| {
        session::open(&primary, &paths, Output::Default, None, false, None, &reads)
    });
    let (job, out) = match opened {
        Ok(State::Fresh(job, out)) => (job, out),
        Ok(_) => return Preview::PartlyExtracted,
        Err(e) if e.is::<PasswordNeeded>() || e.is::<WrongPassword>() => {
            return Preview::NamesEncrypted;
        }
        Err(e) if e.is::<OverBudget>() => return Preview::TooLarge,
        Err(e) if e.is::<Refused>() => return Preview::Refused,
        Err(_) => return Preview::Unreadable,
    };
    // Formats with an index hold their entries in memory before this, but
    // in no more than a few times the archive's size; the page is kept small.
    if job.item_count() > budget.entries {
        return Preview::TooLarge;
    }
    Preview::Listed(Box::new(listed(&job, &out)))
}

fn listed(job: &Job, out: &Path) -> Listed {
    let mut tree = Folder::default();
    let mut encrypted = false;
    for unit in job.units.iter().rev() {
        encrypted |= unit.encrypted;
        for item in &unit.items {
            let parts: Vec<String> = item
                .path
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            let size = match item.kind {
                Kind::File => item.size,
                _ => 0,
            };
            tree.add(&parts, size, &item.kind);
        }
    }
    tree.sort();
    let mut refused = job.extraction_refusal().is_some();
    let space = if refused {
        None
    } else {
        match space(job, out) {
            Ok(space) => Some(space),
            Err(e) => {
                refused = e.is::<Refused>();
                None
            }
        }
    };
    Listed {
        tree,
        entries: job.item_count(),
        size: job.remaining_size(),
        encrypted,
        refused,
        space,
    }
}

/// `hatchzip check`'s plan for the default destination, with no reserve.
/// Measured on macOS 27, the sandbox was told 1 to 2 GB less free space
/// than an unsandboxed `statvfs` of the same disk a moment apart, so the
/// verdict errs towards not fitting.
fn space(job: &Job, out: &Path) -> anyhow::Result<Space> {
    let kept = job.in_place_refusal().is_some();
    let plan = session::plan(job, out, false, 0, kept)?;
    Ok(Space {
        needed: plan.needed,
        free: plan.free,
        fits: plan.fits,
        kept,
        keeping_fits: !kept && plan.normal_fits(),
    })
}

/// A volume of a split set, by its name or, for a `.zip` or `.rar` that may
/// be a set's last or first volume, by the name of the part next to it.
fn is_split_part(path: &Path) -> bool {
    if storage::names_a_volume(path) {
        return true;
    }
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    let sibling = match ext.as_deref() {
        Some("zip") => "z01",
        Some("rar") => "r00",
        _ => return false,
    };
    // Looking at a name next to the archive is allowed; reading it is not.
    path.with_extension(sibling).symlink_metadata().is_ok()
}

/// Formats that decode the whole archive to list it, known by name or, as
/// the core opens an archive by what it starts with, by their magic bytes.
fn is_stream(file: &File, path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let named = [
        ".gz", ".tgz", ".bz2", ".tbz", ".tbz2", ".xz", ".txz", ".zst", ".tzst",
    ]
    .iter()
    .any(|s| name.ends_with(s));
    let mut head = [0u8; 6];
    let mut reader = file;
    let read = reader.read(&mut head).unwrap_or(0);
    let head = &head[..read];
    // Match archive/mod.rs: pzstd can start with a skippable frame.
    let zstd = head.first_chunk::<4>().is_some_and(|bytes| {
        let magic = u32::from_le_bytes(*bytes);
        magic == 0xFD2F_B528 || (magic & 0xFFFF_FFF0) == 0x184D_2A50
    });
    named
        || zstd
        || [
            &[0x1f, 0x8b][..],
            b"BZh",
            &[0xfd, b'7', b'z', b'X', b'Z', 0],
        ]
        .iter()
        .any(|m| head.starts_with(m))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip(dir: &Path, name: &str, files: &[(&str, &[u8])]) -> std::path::PathBuf {
        let path = dir.join(name);
        let mut w = zip::ZipWriter::new(File::create(&path).unwrap());
        for (n, data) in files {
            if n.ends_with('/') {
                w.add_directory(*n, zip::write::SimpleFileOptions::default())
                    .unwrap();
            } else {
                w.start_file(*n, zip::write::SimpleFileOptions::default())
                    .unwrap();
                w.write_all(data).unwrap();
            }
        }
        w.finish().unwrap();
        path
    }

    fn listed(p: Preview) -> Listed {
        match p {
            Preview::Listed(l) => *l,
            other => panic!("not listed: {other:?}"),
        }
    }

    #[test]
    fn lists_a_zip_as_a_tree_with_folder_sizes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = zip(
            tmp.path(),
            "game.zip",
            &[
                ("data/", b""),
                ("data/b.bin", &[1; 300]),
                ("data/A.bin", &[2; 200]),
                ("data/sub/c.txt", b"hello"),
                ("readme.txt", b"hi"),
            ],
        );
        let before = std::fs::read(&path).unwrap();
        let l = listed(preview(&File::open(&path).unwrap(), &path));
        assert_eq!(l.entries, 5);
        assert_eq!(l.size, 507);
        assert_eq!(l.tree.size, 507);
        let data = &l.tree.folders["data"];
        assert_eq!(data.size, 505);
        assert_eq!(data.folders["sub"].size, 5);
        let names: Vec<_> = data.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["A.bin", "b.bin"]);
        assert_eq!(l.tree.files[0].name, "readme.txt");
        assert!(!l.encrypted && !l.refused);
        let space = l.space.expect("a plan");
        assert!(space.needed >= 507 && !space.kept);
        // Read-only: the archive is untouched and nothing appeared next to it.
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let around: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
        assert_eq!(around.len(), 1);
    }

    #[test]
    fn the_plan_is_the_one_check_makes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = zip(tmp.path(), "a.zip", &[("a.bin", &[0; 5000])]);
        let space = listed(preview(&File::open(&path).unwrap(), &path))
            .space
            .unwrap();
        let (primary, paths) = session::locate(&path).unwrap();
        let reads = Arc::new(Reads::default());
        let State::Fresh(job, out) =
            session::open(&primary, &paths, Output::Default, None, false, None, &reads).unwrap()
        else {
            panic!("not fresh")
        };
        let plan = session::plan(&job, &out, false, 0, false).unwrap();
        assert_eq!(space.needed, plan.needed);
        assert_eq!(space.fits, plan.fits);
        assert_eq!(space.keeping_fits, plan.normal_fits());
    }

    #[test]
    fn a_partly_extracted_archive_is_not_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let path = zip(tmp.path(), "a.zip", &[("a.txt", b"a")]);
        std::fs::write(tmp.path().join("a.zip.hatchzip"), b"{}").unwrap();
        assert!(matches!(
            preview(&File::open(&path).unwrap(), &path),
            Preview::PartlyExtracted
        ));
    }

    #[test]
    fn parts_of_split_sets_are_not_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("a.7z.001");
        std::fs::write(&first, b"7z").unwrap();
        assert!(matches!(
            preview(&File::open(&first).unwrap(), &first),
            Preview::SplitPart
        ));
        let last = zip(tmp.path(), "b.zip", &[("a.txt", b"a")]);
        std::fs::write(tmp.path().join("b.z01"), b"").unwrap();
        assert!(matches!(
            preview(&File::open(&last).unwrap(), &last),
            Preview::SplitPart
        ));
    }

    #[test]
    fn a_large_compressed_tar_is_not_decoded() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("big.tar.gz");
        let f = File::create(&path).unwrap();
        f.set_len(STREAM_LIMIT + 1).unwrap();
        assert!(matches!(
            preview(&File::open(&path).unwrap(), &path),
            Preview::TooLarge
        ));
    }

    fn check_large_renamed_stream(head: &[u8]) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("big.zip");
        let mut f = File::create(&path).unwrap();
        f.write_all(head).unwrap();
        f.set_len(STREAM_LIMIT + 1).unwrap();
        assert!(matches!(
            preview(&File::open(&path).unwrap(), &path),
            Preview::TooLarge
        ));
    }

    #[test]
    fn a_large_stream_under_another_name_is_not_decoded() {
        check_large_renamed_stream(&[0x1f, 0x8b, 8, 0]);
        check_large_renamed_stream(&0xFD2F_B528u32.to_le_bytes());
    }

    #[test]
    fn zstd_skippable_magic_at_the_low_end_stops_preview() {
        check_large_renamed_stream(&0x184D_2A50u32.to_le_bytes());
    }

    #[test]
    fn zstd_skippable_magic_at_the_high_end_stops_preview() {
        check_large_renamed_stream(&0x184D_2A5Fu32.to_le_bytes());
    }

    #[test]
    fn zstd_skippable_magic_must_be_complete_and_in_range() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("other.zip");
        let check = |head: &[u8]| {
            std::fs::write(&path, head).unwrap();
            assert!(!is_stream(&File::open(&path).unwrap(), &path), "{head:x?}");
        };
        check(&0x184D_2A4Fu32.to_le_bytes());
        check(&0x184D_2A60u32.to_le_bytes());
        let magic = 0x184D_2A50u32.to_le_bytes();
        for len in 0..4 {
            check(&magic[..len]);
        }
    }

    /// A `.tar.zst` of `files`, each `size` bytes of zeros.
    fn tar_zst(dir: &Path, files: usize, size: usize) -> std::path::PathBuf {
        let path = dir.join("bomb.tar.zst");
        let encoder = zstd::Encoder::new(File::create(&path).unwrap(), 19).unwrap();
        let mut tar = tar::Builder::new(encoder);
        let zeros = vec![0u8; size];
        for i in 0..files {
            let mut header = tar::Header::new_gnu();
            header.set_size(size as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, format!("d/{i}"), &zeros[..])
                .unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        path
    }

    fn within(path: &Path, entries: usize, decoded: u64, time: Duration) -> Preview {
        let budget = Budget {
            entries,
            decoded,
            until: Some(Instant::now() + time),
        };
        preview_within(&File::open(path).unwrap(), path, budget)
    }

    #[test]
    fn a_stream_of_too_many_entries_stops_early() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tar_zst(tmp.path(), 2_000, 0);
        let hour = Duration::from_secs(3600);
        assert!(matches!(
            within(&path, 1_000, u64::MAX, hour),
            Preview::TooLarge
        ));
        let Preview::Listed(l) = within(&path, 2_000, u64::MAX, hour) else {
            panic!("2,000 entries fit a budget of 2,000");
        };
        assert_eq!(l.entries, 2_000);
    }

    #[test]
    fn the_real_budget_turns_away_an_entry_bomb() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tar_zst(tmp.path(), BUDGET_ENTRIES + 50_000, 0);
        // Not timed: a slow runner may reach the deadline first, which
        // turns it away all the same.
        assert!(matches!(
            preview(&File::open(&path).unwrap(), &path),
            Preview::TooLarge
        ));
    }

    /// A `.tar.zst` whose tar is followed by `zeros` more bytes of zeros
    /// after its end, and before that holds a folder whose header claims
    /// `claimed` bytes, which are there and skipped. Neither is data the
    /// walk reports.
    fn tar_zst_skipped(dir: &Path, claimed: u64, zeros: usize) -> std::path::PathBuf {
        let path = dir.join("skipped.tar.zst");
        let encoder = zstd::Encoder::new(File::create(&path).unwrap(), 3).unwrap();
        let mut tar = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(claimed);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, "d/", std::io::repeat(0).take(claimed))
            .unwrap();
        let mut encoder = tar.into_inner().unwrap();
        std::io::copy(&mut std::io::repeat(0).take(zeros as u64), &mut encoder).unwrap();
        encoder.finish().unwrap();
        path
    }

    #[test]
    fn what_a_tar_skips_counts_towards_the_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let hour = Duration::from_secs(3600);
        let skipped = tar_zst_skipped(tmp.path(), 8 << 20, 0);
        assert!(matches!(
            within(&skipped, 10, 1 << 20, hour),
            Preview::TooLarge
        ));
        assert!(matches!(
            within(&skipped, 10, u64::MAX, Duration::ZERO),
            Preview::TooLarge
        ));
        let tmp = tempfile::tempdir().unwrap();
        let trailer = tar_zst_skipped(tmp.path(), 0, 8 << 20);
        assert!(matches!(
            within(&trailer, 10, 1 << 20, hour),
            Preview::TooLarge
        ));
        assert!(!matches!(
            within(&trailer, 10, u64::MAX, hour),
            Preview::TooLarge
        ));
    }

    #[test]
    fn a_stream_that_decodes_too_far_or_too_long_stops() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tar_zst(tmp.path(), 1, 8 << 20);
        assert!(std::fs::metadata(&path).unwrap().len() < 64 << 10);
        let hour = Duration::from_secs(3600);
        assert!(matches!(
            within(&path, 10, 1 << 20, hour),
            Preview::TooLarge
        ));
        assert!(matches!(
            within(&path, 10, u64::MAX, Duration::ZERO),
            Preview::TooLarge
        ));
        assert!(matches!(
            within(&path, 10, u64::MAX, hour),
            Preview::Listed(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_where_it_would_extract_is_a_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let path = zip(tmp.path(), "a.zip", &[("a/b.txt", b"hi")]);
        std::os::unix::fs::symlink(tmp.path().join("elsewhere"), tmp.path().join("a")).unwrap();
        let preview = preview(&File::open(&path).unwrap(), &path);
        let refused = match &preview {
            Preview::Refused => true,
            Preview::Listed(l) => l.refused,
            _ => false,
        };
        assert!(refused, "{preview:?}");
    }

    #[test]
    fn garbage_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("x.zip");
        std::fs::write(&path, b"not a zip at all").unwrap();
        assert!(matches!(
            preview(&File::open(&path).unwrap(), &path),
            Preview::Unreadable
        ));
    }

    #[test]
    fn folder_size_saturates_on_overflowing_entries() {
        let mut root = Folder::default();
        let half = (u64::MAX / 2) + 1;
        root.add(&["dir".into(), "a".into()], half, &Kind::File);
        root.add(&["dir".into(), "b".into()], half, &Kind::File);
        assert_eq!(root.size, u64::MAX);
        assert_eq!(root.folders["dir"].size, u64::MAX);
    }
}
