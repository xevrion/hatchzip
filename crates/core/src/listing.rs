//! Checking an archive from its listing alone, before the archive is on
//! disk: a caller that reads an index itself, such as a ZIP central
//! directory fetched over the network, hands over each unit's offset and
//! its entries' names, sizes and kinds. [`Listing::new`] refuses what
//! opening a fresh archive refuses about its entries, and
//! [`Listing::plan`] answers whether the extraction would fit, with the
//! same replay [`session::plan`] runs.
//!
//! Nothing here opens, creates or writes a file. What only the archive's
//! bytes can show (overlapping ZIP entries, a damaged stream, a wrong
//! password, a format's own refusals) is still checked when the archive is
//! opened with [`session::open`], as for any other.

use std::path::Path;

use anyhow::{Result, bail};

use crate::archive::{Item, Kind, Unit, safe_path};
use crate::engine::{self, CaseClashes};
use crate::fsutil;
use crate::session::{self, SpacePlan};

/// One entry as the archive's index names it.
#[derive(Clone, Debug)]
pub struct Entry {
    /// The name as stored, separators and all. It goes through
    /// [`safe_path`], so `..`, NUL bytes and drive letters are refused and
    /// leading slashes dropped.
    pub name: String,
    /// The size once extracted.
    pub size: u64,
    /// For [`Kind::HardLink`], the target is the stored name of the entry
    /// it links to, checked like [`Entry::name`].
    pub kind: Kind,
}

/// A byte range of the archive that decodes on its own: a ZIP entry from
/// its local header, a 7z solid block, a tar entry from its first header.
#[derive(Clone, Debug)]
pub struct ListedUnit {
    /// Where the unit's bytes begin in the archive.
    pub start: u64,
    pub entries: Vec<Entry>,
}

/// An archive's units, checked as a fresh extraction checks them.
pub struct Listing {
    /// Highest offset first, as the engine extracts them.
    units: Vec<Unit>,
    len: u64,
    tail_start: u64,
    case_clashes: CaseClashes,
}

impl Listing {
    /// Checks the units of an archive `len` bytes long whose index, and
    /// whatever else follows the last unit, starts at `tail_start`.
    ///
    /// Refused here, with the same messages as when the archive is opened:
    /// a name that leaves the output folder, a name this system can't
    /// create (a device name or a trailing dot on Windows, a name longer
    /// than the filesystem allows), an entry listed twice, a file or link
    /// where another entry needs a folder, a hard link to anything but a
    /// file in the listing, names ending in `.hatchzip-part` or the
    /// progress file suffixes, data past the end of the archive, two units
    /// at one offset and sizes no disk holds. Names that differ only in
    /// case depend on the destination: see [`Listing::check_destination`].
    pub fn new(len: u64, tail_start: u64, units: Vec<ListedUnit>) -> Result<Self> {
        let mut checked = Vec::with_capacity(units.len());
        for (key, unit) in units.into_iter().enumerate() {
            let mut items = Vec::with_capacity(unit.entries.len());
            for entry in unit.entries {
                if let Some(item) = item(entry)? {
                    items.push(item);
                }
            }
            checked.push(Unit {
                start: unit.start,
                key,
                items,
                encrypted: false,
            });
        }
        engine::check_units(&mut checked, len, tail_start, len)?;
        let case_clashes = engine::check_layout(&checked)?;
        Ok(Self {
            units: checked,
            len,
            tail_start,
            case_clashes,
        })
    }

    /// The units as the engine sees them: highest offset first, with
    /// relative paths.
    pub fn units(&self) -> &[Unit] {
        &self.units
    }

    /// Refuses `out` as the output folder when a fresh extraction into it
    /// would be refused for what the listing holds: names that differ only
    /// in case where the folder they meet in isn't known to keep them
    /// apart, a full path longer than this system allows, a link on the way
    /// to an entry, and a destination that can't become a folder. Files
    /// already at the entries' paths are not looked at: whether those are
    /// replaced is the extraction's choice.
    pub fn check_destination(&self, out: &Path) -> Result<()> {
        self.case_clashes.check(out)?;
        session::check_path_lengths(&self.units, out)?;
        session::no_links_on_the_way(&self.units, out)?;
        session::check_destination(out, false)
    }

    /// `(peak, end)` as [`Job::space_needed`](crate::engine::Job::space_needed)
    /// returns it for a fresh extraction. Every unit is counted as held
    /// whole until it commits: a large entry that could free its own bytes
    /// while it streams needs its data offsets, which a listing doesn't
    /// have. So `peak` is never below what `hatchzip check` asks for the
    /// same archive, and can be above it for one large stored or deflated
    /// entry on a filesystem that punches holes.
    pub fn space_needed(&self, reclaims: bool) -> (u64, i128) {
        let tail = self.len - self.tail_start;
        engine::replay(&self.units, self.len, tail, true, reclaims, |_, _| None)
    }

    /// The space plan for extracting into `out` an archive that sits, or
    /// will sit, in `archive_dir`, after [`Listing::check_destination`].
    /// The archive is assumed to be on that disk already: a caller that
    /// still has to download it there needs its length free on top.
    pub fn plan(
        &self,
        out: &Path,
        archive_dir: &Path,
        keep_free: u64,
        keep_archive: bool,
    ) -> Result<SpacePlan> {
        self.check_destination(out)?;
        let reclaims = fsutil::same_filesystem(archive_dir, out);
        let free = fsutil::available_space(out)?;
        let (normal_needs, normal_end) = self.space_needed(false);
        let (in_place_needs, in_place_end) = self.space_needed(reclaims);
        // The saved index is deleted at the end, when the archive is kept too.
        let tail = (self.len - self.tail_start) as i128;
        let normal_end = normal_end - if reclaims { tail } else { 0 };
        let (needed, end) = if keep_archive {
            (normal_needs, normal_end)
        } else {
            (in_place_needs, in_place_end)
        };
        let fits = free >= needed + keep_free;
        Ok(SpacePlan {
            free,
            needed,
            keep_free,
            fits,
            free_after: (free as i128 - end).max(0) as u64,
            keep_archive,
            normal_needs,
            in_place_needs,
            either: true,
            reclaims,
            solid_block_bound: !fits
                && !keep_archive
                && self
                    .units
                    .iter()
                    .any(|u| u.items.len() > 1 && u.size() > free),
            archive_kept_whole: false,
        })
    }
}

/// The entry as the engine extracts it, or `None` for a folder entry that
/// names the output folder itself, such as the `./` at the top of many
/// tarballs.
fn item(entry: Entry) -> Result<Option<Item>> {
    let Entry { name, size, kind } = entry;
    let kind = match kind {
        Kind::HardLink(target) => {
            let Some(target) = safe_path(&target.to_string_lossy()) else {
                bail!(
                    "hard link '{name}' points outside the destination folder; extraction refused"
                );
            };
            Kind::HardLink(target)
        }
        kind => kind,
    };
    let Some(path) = safe_path(&name) else {
        let itself = name.split(['/', '\\']).all(|p| p.is_empty() || p == ".");
        if kind == Kind::Dir && itself {
            return Ok(None);
        }
        bail!("'{name}' would be written outside the destination folder; extraction refused");
    };
    Ok(Some(Item {
        path,
        size,
        kind,
        mode: None,
        mtime: None,
    }))
}

/// Builds a listing from bare paths, for callers that only want the name
/// checks: every name a file of size 0 in a unit of its own.
pub fn check_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<()> {
    let units: Vec<ListedUnit> = names
        .into_iter()
        .enumerate()
        .map(|(i, name)| ListedUnit {
            start: i as u64,
            entries: vec![Entry {
                name: name.to_owned(),
                size: 0,
                kind: Kind::File,
            }],
        })
        .collect();
    let len = units.len() as u64 + 1;
    Listing::new(len, len - 1, units).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn file(name: &str, size: u64) -> Entry {
        Entry {
            name: name.into(),
            size,
            kind: Kind::File,
        }
    }

    fn entry(name: &str, kind: Kind) -> Entry {
        Entry {
            name: name.into(),
            size: 0,
            kind,
        }
    }

    /// One unit per entry, 100 bytes apart, with a 50 byte index after them,
    /// as a ZIP lays them out.
    fn zip_like(entries: Vec<Entry>) -> Result<Listing> {
        let units: Vec<ListedUnit> = entries
            .into_iter()
            .enumerate()
            .map(|(i, e)| ListedUnit {
                start: i as u64 * 100,
                entries: vec![e],
            })
            .collect();
        let tail_start = units.len() as u64 * 100;
        Listing::new(tail_start + 50, tail_start, units)
    }

    fn refusal(entries: Vec<Entry>) -> String {
        format!("{:#}", zip_like(entries).err().expect("refused"))
    }

    #[test]
    fn names_that_leave_the_folder_are_refused() {
        for name in [
            "../evil",
            "a/../../evil",
            "a/..",
            "C:/evil",
            "C:\\evil",
            "a\0b",
            "",
        ] {
            let err = refusal(vec![file("ok.txt", 1), file(name, 1)]);
            assert!(
                err.contains("outside the destination folder"),
                "{name:?}: {err}"
            );
        }
        let err = refusal(vec![
            file("a", 1),
            entry("link", Kind::HardLink("../a".into())),
        ]);
        assert!(err.contains("points outside"), "{err}");
    }

    #[test]
    fn safe_names_are_accepted_and_made_relative() {
        let listing = zip_like(vec![
            file("/abs/a.txt", 1),
            file("./b.txt", 2),
            file("c\\d.txt", 3),
            entry("./", Kind::Dir),
        ])
        .unwrap();
        let mut paths: Vec<_> = listing
            .units()
            .iter()
            .flat_map(|u| &u.items)
            .map(|i| i.path.clone())
            .collect();
        paths.sort();
        let want: Vec<PathBuf> = ["abs/a.txt", "b.txt", "c/d.txt"]
            .iter()
            .map(PathBuf::from)
            .collect();
        assert_eq!(paths, want);
        assert!(check_names(["docs/readme.txt", "src/main.rs"]).is_ok());
    }

    /// Device names are this system's call, exactly as when an archive is
    /// opened: refused on Windows, ordinary names elsewhere.
    #[test]
    fn names_this_system_cannot_create_are_refused() {
        for name in ["CON", "dir/nul.txt", "LPT1", "trailing."] {
            let refused = crate::platform::name_problem(name.rsplit('/').next().unwrap());
            let got = check_names([name]);
            assert_eq!(got.is_err(), refused.is_some(), "{name}: {got:?}");
            if let Err(e) = got {
                assert!(e.to_string().contains("cannot be created"), "{e}");
            }
        }
        let long = "x".repeat(250);
        let err = format!("{:#}", check_names([long.as_str()]).unwrap_err());
        assert!(err.contains("cannot be created"), "{err}");
    }

    #[test]
    fn layout_problems_are_refused() {
        let twice = refusal(vec![file("a/b.txt", 1), file("a/b.txt", 1)]);
        assert!(twice.contains("more than once"), "{twice}");
        let file_folder = refusal(vec![file("d", 1), file("d/inner.txt", 1)]);
        assert!(file_folder.contains("requires a folder"), "{file_folder}");
        let inside_link = refusal(vec![entry("d", Kind::Symlink), file("d/inner.txt", 1)]);
        assert!(inside_link.contains("requires a folder"), "{inside_link}");
        let dangling = refusal(vec![entry("l", Kind::HardLink("gone".into()))]);
        assert!(dangling.contains("not a file in the archive"), "{dangling}");
        let part = refusal(vec![file("a.TXT.HatchZip-Part", 1)]);
        assert!(part.contains(".hatchzip-part"), "{part}");
        let journal = refusal(vec![file("game.zip.hatchzip", 1)]);
        assert!(journal.contains("progress files"), "{journal}");
        assert!(check_names(["dir/game.zip.hatchzip-tail"]).is_err());
    }

    #[test]
    fn units_the_engine_would_refuse_are_refused() {
        let at = |start: u64, name: &str| ListedUnit {
            start,
            entries: vec![file(name, 1)],
        };
        let shared = Listing::new(300, 200, vec![at(0, "a"), at(0, "b")]);
        assert!(format!("{:#}", shared.err().unwrap()).contains("same offset"));
        let past = Listing::new(300, 200, vec![at(0, "a"), at(300, "b")]);
        assert!(past.err().unwrap().is::<crate::archive::Damaged>());
        let huge = zip_like(vec![file("a", 1 << 62), file("b", 1 << 62)]);
        assert!(huge.err().unwrap().is::<crate::archive::Damaged>());
    }

    /// The clash is found from the names alone; whether it is refused
    /// depends on the folder, as it does for an archive.
    #[test]
    fn names_that_differ_only_in_case_depend_on_the_destination() {
        let listing = zip_like(vec![file("Makefile", 1), file("makefile", 1)]).unwrap();
        assert!(listing.case_clashes.met_in.contains_key(Path::new("")));
        let out = tempfile::tempdir().unwrap();
        let got = listing.check_destination(out.path());
        assert_eq!(
            got.is_err(),
            !engine::keeps_case_apart(out.path()),
            "{got:?}"
        );
        if let Err(e) = got {
            assert!(e.to_string().contains("differ only in case"), "{e}");
        }
        let apart = zip_like(vec![file("Makefile", 1), file("src/makefile", 1)]).unwrap();
        assert!(apart.check_destination(out.path()).is_ok());
    }

    #[test]
    fn a_destination_that_is_a_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::write(&out, b"").unwrap();
        let listing = zip_like(vec![file("a.txt", 1)]).unwrap();
        let err = listing.check_destination(&out).unwrap_err();
        assert!(err.to_string().contains("not a folder"), "{err}");
    }

    /// Three 10 KiB files, each rounded up to 12 KiB of 4 KiB blocks, in
    /// units of 150, 100 and 100 bytes with a 50 byte index: kept, every
    /// file and the saved index; in place, the last unit done peaks with
    /// every file out and only its own 100 bytes of archive left.
    #[test]
    fn the_replay_counts_files_and_frees_units() {
        let listing = zip_like((0..3).map(|i| file(&format!("f{i}"), 10_240)).collect()).unwrap();
        assert_eq!(
            listing.space_needed(false),
            (50 + 3 * 12_288, 50 + 3 * 12_288)
        );
        let (peak, end) = listing.space_needed(true);
        assert_eq!(peak, 50 + 3 * 12_288 - 250);
        assert_eq!(end, 3 * 12_288 - 350);
    }

    #[test]
    fn a_listing_that_fits_and_one_that_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let small = zip_like(vec![file("a.txt", 4096)]).unwrap();
        let plan = small.plan(&out, dir.path(), 0, false).unwrap();
        assert!(plan.reclaims && plan.either);
        assert_eq!(plan.needed, plan.in_place_needs);
        assert_eq!(plan.fits, plan.free >= plan.needed);
        // Hardly any disk lacks a few KiB, and none holds a petabyte.
        assert!(plan.fits, "{} free", plan.free);
        let huge = zip_like(vec![file("a.bin", 1 << 50), file("b.bin", 1)]).unwrap();
        let plan = huge.plan(&out, dir.path(), 0, true).unwrap();
        assert!(!plan.fits);
        assert!(!plan.normal_fits());
        assert_eq!(plan.needed, plan.normal_needs);
        assert!(plan.needed >= 1 << 50);
        // Nothing was created by planning.
        assert!(!out.exists());
    }
}
