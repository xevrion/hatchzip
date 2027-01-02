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
//!
//! Names follow one rule for every format, [`safe_path`], which is stricter
//! than the ZIP and tar parsers in a few cases: a ZIP name such as `a/../b`
//! or `C:/x`, which the ZIP parser resolves to `b` and `x`, is refused here,
//! and so is a tar folder entry whose name leaves the output folder, such as
//! `../x/`, which the tar parser skips. A listing never accepts a name that
//! opening the archive refuses.

use std::path::Path;

use anyhow::{Result, bail};

use crate::archive::{self, Item, Kind, Unit, safe_path};
use crate::engine::{self, CaseClashes};
use crate::fsutil;
use crate::session::{self, SpacePlan};

/// What an entry is, as the archive's index records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    /// Its size is the length of the link target, as tar and ZIP count it.
    Symlink,
    /// A hard link to the entry stored under this name, checked like
    /// [`Entry::name`]. Its own size is ignored: it is counted at its
    /// target's size, since links are copied where the filesystem can't
    /// hard link.
    HardLink(String),
    /// A sparse file, such as a GNU tar sparse entry. Refused.
    Sparse,
    /// Anything else the index can record, such as a device or a FIFO,
    /// named for the message. Refused, as the tar parser refuses it.
    Other(String),
}

/// One entry as the archive's index names it.
#[derive(Clone, Debug)]
pub struct Entry {
    /// The name as stored, separators and all. It goes through
    /// [`safe_path`], so `..`, NUL bytes and drive letters are refused and
    /// leading slashes dropped.
    pub name: String,
    /// The size once extracted.
    pub size: u64,
    pub kind: EntryKind,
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
    /// What a fresh run's own files take on the output's disk, as
    /// [`crate::engine::Job::side_files`] counts them for an opened archive.
    /// A listing does not know whether an entry will be streamed, so the
    /// journal is given room for a resume point whatever the format.
    /// The archive's own path, in `archive_dir`, is counted as long as a
    /// name can be.
    pub fn side_files(&self, out: &Path, archive_dir: &Path, alloc: fsutil::Alloc) -> u64 {
        let case = self.case_clashes.folders_json_len();
        let archive = serde_json::to_vec(archive_dir).map_or(0, |b| b.len() as u64) + 6 * 255;
        let journal = engine::journal_bound_of(&self.units, true, false, 0, 0)
            .saturating_add(archive)
            .saturating_add(engine::journal_bound_in(&self.units, out, case))
            .saturating_add(crate::renames::Renames::plan(&self.units).map_or(0, |r| r.json_len()));
        engine::side_files(
            &self.units,
            self.len - self.tail_start,
            journal,
            true,
            alloc,
        )
    }

    /// Checks the units of an archive `len` bytes long whose index, and
    /// whatever else follows the last unit, starts at `tail_start`.
    ///
    /// Refused here, with the same messages as when the archive is opened:
    /// a name that leaves the output folder, a name this system can't
    /// create (a device name or a trailing dot on Windows, a name longer
    /// than the filesystem allows), an entry listed twice, a file or link
    /// where another entry needs a folder, a hard link to anything but a
    /// file in the listing, sparse files, devices and other entries that
    /// can't be created, names ending in `.hatchzip-part` or the progress
    /// file suffixes, data past the end of the archive, two units at one
    /// offset, sizes no disk holds and more than 1 GB after the last unit.
    /// Names that differ only in case depend on the destination: see
    /// [`Listing::check_destination`].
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
        archive::size_links(checked.iter_mut().flat_map(|u| &mut u.items));
        engine::check_tail(len, tail_start)?;
        let dangling_hard_link = engine::check_hard_links(&checked).err();
        crate::renames::Renames::plan(&checked)?.apply(&mut checked);
        engine::check_units(&mut checked, len, tail_start, len, false)?;
        // A unit left empty, such as one holding only `./`, is one the
        // parsers never make: its bytes go with the unit below it.
        checked.retain(|u| !u.items.is_empty());
        let case_clashes = engine::check_layout(&checked)?;
        if let Some(err) = dangling_hard_link {
            return Err(err);
        }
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
    /// apart, a name that Windows may also give another entry as its short
    /// one, a full path longer than this system allows, a link on the way
    /// to an entry, and a destination that can't become a folder. A
    /// relative `out` is resolved against the current folder first, as an
    /// extraction resolves it. Files already at the entries' paths are not
    /// looked at: whether those are replaced is the extraction's choice.
    ///
    /// A folder the person named may itself be a link. One the caller
    /// worked out, such as from the archive's name, goes through
    /// [`Listing::check_default_destination`] instead.
    pub fn check_destination(&self, out: &Path) -> Result<()> {
        let out = std::path::absolute(out)?;
        self.case_clashes.check(&out)?;
        self.case_clashes.check_short_names(&out)?;
        session::check_path_lengths(&self.units, &out)?;
        session::no_links_on_the_way(&self.units, &out)?;
        session::check_destination(&out, false)
    }

    /// [`Listing::check_destination`] for an output folder the caller
    /// worked out rather than one the person named: a link there is
    /// refused, as [`session::open`] refuses one at the folder it names
    /// after the archive.
    pub fn check_default_destination(&self, out: &Path) -> Result<()> {
        session::refuse_linked_default(&std::path::absolute(out)?)?;
        self.check_destination(out)
    }

    /// `(peak, end)` as [`Job::space_needed`](crate::engine::Job::space_needed)
    /// returns it for a fresh extraction. Every unit is counted as held
    /// whole until it commits: a large entry that could free its own bytes
    /// while it streams needs its data offsets, which a listing doesn't
    /// have. So `peak` is never below what `hatchzip check` asks for the
    /// same archive, and can be above it for one large stored or deflated
    /// entry on a filesystem that punches holes. `alloc` is how the output's
    /// disk allocates files ([`fsutil::Alloc::of`]).
    pub fn space_needed(&self, reclaims: bool, alloc: impl Into<fsutil::Alloc>) -> (u64, i128) {
        engine::replay(
            &self.units,
            self.len,
            true,
            reclaims,
            alloc.into(),
            |_, _| None,
        )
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
        let out = std::path::absolute(out)?;
        self.check_destination(&out)?;
        let reclaims = fsutil::same_filesystem(archive_dir, &out);
        let free = fsutil::available_space(&out)?;
        let alloc = fsutil::Alloc::of(&out);
        // The run's own files, there from start to end and deleted then.
        let side = self.side_files(&out, archive_dir, alloc);
        let (normal_needs, normal_end) = self.space_needed(false, alloc);
        let (in_place_needs, in_place_end) = self.space_needed(reclaims, alloc);
        let (normal_needs, in_place_needs) = (normal_needs + side, in_place_needs + side);
        let (needed, end) = if keep_archive {
            (normal_needs, normal_end)
        } else {
            (in_place_needs, in_place_end)
        };
        let fits = fits_with_margin(free, needed, keep_free);
        Ok(SpacePlan {
            free,
            needed,
            keep_free,
            fits,
            free_after: (free as i128 - end).max(0) as u64,
            // Compare final usage, before free_after is clamped on a tight disk.
            freed: (normal_end - end).max(0) as u64,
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
            file_bound: None,
            in_place_estimated: false,
            shared: 0,
            snapshot: 0,
            shared_bound: false,
        })
    }
}

/// A caller supplies `keep_free` directly, without the CLI's size parser.
/// Adding it to `needed` must never wrap: a wrapped margin would report a
/// fit when the disk plainly cannot hold the files and the margin.
fn fits_with_margin(free: u64, needed: u64, keep_free: u64) -> bool {
    free >= needed.saturating_add(keep_free)
}

/// An entry name as one line of text: a newline or other control character
/// in it is shown escaped (`\n`), so it can't break a message or a listing
/// across lines or pass for another entry.
pub fn one_line(name: impl AsRef<std::ffi::OsStr>) -> String {
    let mut out = String::new();
    for c in name.as_ref().to_string_lossy().chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// The entry as the engine extracts it, or `None` for a folder entry that
/// names the output folder itself, such as the `./` at the top of many
/// tarballs.
fn item(entry: Entry) -> Result<Option<Item>> {
    let Entry { name, size, kind } = entry;
    let shown = one_line(&name);
    let kind = match kind {
        EntryKind::File => Kind::File,
        EntryKind::Dir => Kind::Dir,
        EntryKind::Symlink => Kind::Symlink,
        EntryKind::HardLink(target) => {
            let Some(target) = safe_path(&target) else {
                bail!(
                    "hard link '{shown}' points outside the destination folder; extraction refused"
                );
            };
            Kind::HardLink(target)
        }
        EntryKind::Sparse => bail!("'{shown}' is a sparse file, which is not supported"),
        EntryKind::Other(what) => {
            bail!(
                "'{shown}' is {}, which HatchZip cannot create",
                other_kind(&what)
            )
        }
    };
    let Some(path) = safe_path(&name) else {
        let itself = name.split(['/', '\\']).all(|p| p.is_empty() || p == ".");
        if kind == Kind::Dir && itself {
            return Ok(None);
        }
        bail!("'{shown}' would be written outside the destination folder; extraction refused");
    };
    Ok(Some(Item {
        path,
        size,
        kind,
        mode: None,
        mtime: None,
    }))
}

/// An [`EntryKind::Other`] name in plain words, with its article. Callers
/// tend to pass the tar crate's type names (`Fifo`, `Char`, `Block`), which
/// read as code. The words match the tar parser's own refusals; the two
/// mappings stay apart because one takes a `tar::EntryType` and this one
/// whatever name the index gave.
fn other_kind(what: &str) -> String {
    match what.to_ascii_lowercase().as_str() {
        "fifo" => "a named pipe (FIFO)".into(),
        "char" => "a character device".into(),
        "block" => "a block device".into(),
        _ => format!("an entry of unknown type '{what}'"),
    }
}

/// Builds a listing from bare paths, for callers that only want the name
/// checks: every name an entry of size 0 in a unit of its own, a folder
/// when it ends in `/` or `\`, a file otherwise.
pub fn check_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<()> {
    let units: Vec<ListedUnit> = names
        .into_iter()
        .enumerate()
        .map(|(i, name)| ListedUnit {
            start: i as u64,
            entries: vec![Entry {
                name: name.to_owned(),
                size: 0,
                kind: if name.ends_with(['/', '\\']) {
                    EntryKind::Dir
                } else {
                    EntryKind::File
                },
            }],
        })
        .collect();
    let len = units.len() as u64 + 1;
    Listing::new(len, len - 1, units).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ENTRY_RECORD;
    use std::path::PathBuf;

    fn file(name: &str, size: u64) -> Entry {
        Entry {
            name: name.into(),
            size,
            kind: EntryKind::File,
        }
    }

    fn entry(name: &str, kind: EntryKind) -> Entry {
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

    /// A margin from a caller instead of the CLI must not wrap into a fit.
    /// Without saturating, 1 + u64::MAX wraps to 0 and any disk fits.
    #[test]
    fn a_margin_that_overflows_never_wraps_into_a_fit() {
        assert!(fits_with_margin(100, 40, 60));
        assert!(!fits_with_margin(100, 41, 60));
        assert!(!fits_with_margin(u64::MAX - 1, 1, u64::MAX));
        assert!(fits_with_margin(u64::MAX, 1, u64::MAX));
    }

    /// `a/../b` and `C:/evil` are refused here though the ZIP parser
    /// resolves them inside the folder: the listing is the stricter one.
    #[test]
    fn names_that_leave_the_folder_are_refused() {
        for name in [
            "../evil",
            "a/../../evil",
            "a/..",
            "a/../b",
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
            entry("link", EntryKind::HardLink("../a".into())),
        ]);
        assert!(err.contains("points outside"), "{err}");
    }

    #[test]
    fn safe_names_are_accepted_and_made_relative() {
        let listing = zip_like(vec![
            file("/abs/a.txt", 1),
            file("./b.txt", 2),
            file("c\\d.txt", 3),
            entry("./", EntryKind::Dir),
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
        assert!(check_names(["docs/", "docs/readme.txt", "src\\", "src/main.rs"]).is_ok());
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
        assert!(check_names(["x".repeat(255).as_str()]).is_ok());
        let long = "x".repeat(256);
        let err = format!("{:#}", check_names([long.as_str()]).unwrap_err());
        assert!(err.contains("cannot be created"), "{err}");
    }

    #[test]
    fn layout_problems_are_refused() {
        let twice = refusal(vec![file("a/b.txt", 1), file("a/b.txt", 1)]);
        assert!(twice.contains("more than once"), "{twice}");
        let file_folder = refusal(vec![file("d", 1), file("d/inner.txt", 1)]);
        assert!(file_folder.contains("requires a folder"), "{file_folder}");
        let inside_link = refusal(vec![entry("d", EntryKind::Symlink), file("d/inner.txt", 1)]);
        assert!(inside_link.contains("requires a folder"), "{inside_link}");
        let dangling = refusal(vec![entry("l", EntryKind::HardLink("gone".into()))]);
        assert!(
            dangling.contains("not a file or symbolic link in the archive"),
            "{dangling}"
        );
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
        let tail = Listing::new(2_000_000_200, 200, vec![at(0, "a"), at(100, "b")]);
        let tail = format!("{:#}", tail.err().unwrap());
        assert!(tail.contains("after its last entry"), "{tail}");
    }

    #[test]
    fn entries_that_cannot_be_created_are_refused() {
        let sparse = refusal(vec![entry("disk.img", EntryKind::Sparse)]);
        assert!(sparse.contains("sparse file"), "{sparse}");
        let fifo = refusal(vec![entry("pipe", EntryKind::Other("Fifo".into()))]);
        assert!(
            fifo.contains("'pipe' is a named pipe (FIFO), which HatchZip cannot create"),
            "{fifo}"
        );
        assert!(!fifo.contains("Fifo"), "{fifo}");
        let char = refusal(vec![entry("tty", EntryKind::Other("Char".into()))]);
        assert!(char.contains("'tty' is a character device"), "{char}");
        let block = refusal(vec![entry("sda", EntryKind::Other("Block".into()))]);
        assert!(block.contains("'sda' is a block device"), "{block}");
        let odd = refusal(vec![entry("x", EntryKind::Other("V".into()))]);
        assert!(odd.contains("'x' is an entry of unknown type 'V'"), "{odd}");
    }

    /// A tar header stores 0 for a hard link, and the link may come before
    /// its file. It is counted at its target's size, as when the tar is
    /// opened, since a filesystem without hard links gets a copy.
    #[test]
    fn hard_links_count_at_their_targets_size() {
        let link = entry("link", EntryKind::HardLink("./data.bin".into()));
        let listing = zip_like(vec![link, file("data.bin", 10_240)]).unwrap();
        // The output folder, and two files of 12 KiB each with their
        // records. The run's own files are added by the plan.
        assert_eq!(
            listing.space_needed(false, 4096).0,
            4096 + 2 * (12_288 + ENTRY_RECORD)
        );
        let total: u64 = listing
            .units()
            .iter()
            .flat_map(|u| &u.items)
            .map(|i| i.size)
            .sum();
        assert_eq!(total, 2 * 10_240);
    }

    /// The `./` unit holds nothing, so its bytes go with the unit below,
    /// as the tar parser leaves them.
    #[test]
    fn units_left_empty_are_dropped() {
        let listing = Listing::new(
            1_600,
            1_536,
            vec![
                ListedUnit {
                    start: 0,
                    entries: vec![file("a", 1)],
                },
                ListedUnit {
                    start: 1_024,
                    entries: vec![entry("./", EntryKind::Dir)],
                },
                ListedUnit {
                    start: 512,
                    entries: vec![file("b", 1)],
                },
            ],
        )
        .unwrap();
        let starts: Vec<u64> = listing.units().iter().map(|u| u.start).collect();
        assert_eq!(starts, [512, 0]);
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

    /// A relative folder is measured where it resolves to, so a name that
    /// only fits under the short relative path is refused.
    #[test]
    fn a_relative_destination_is_measured_resolved() {
        let max = crate::platform::MAX_PATH_LEN;
        let mut name = String::new();
        while name.len() + 200 < max - "out/".len() {
            name.push_str(&"x".repeat(199));
            name.push('/');
        }
        name.push_str(&"y".repeat(max - "out/".len() - name.len()));
        let listing = zip_like(vec![file(&name, 1)]).unwrap();
        assert!(crate::platform::path_len(&Path::new("out").join(&name)) <= max);
        let err = format!(
            "{:#}",
            listing.check_destination(Path::new("out")).unwrap_err()
        );
        assert!(err.contains("longer than this system allows"), "{err}");
    }

    /// A link at a folder the caller worked out is refused; one the person
    /// named is theirs to choose.
    #[test]
    fn a_linked_default_destination_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let out = dir.path().join("out");
        if crate::platform::link_folder(&out, &real).is_err() {
            // Windows without the right to make links.
            return;
        }
        let listing = zip_like(vec![file("a.txt", 1)]).unwrap();
        assert!(listing.check_destination(&out).is_ok());
        let err = listing.check_default_destination(&out).unwrap_err();
        assert!(err.to_string().contains("is a link"), "{err}");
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

    /// Three 10 KiB files, each rounded up to 12 KiB of 4 KiB blocks plus
    /// its record, in units of 150, 100 and 100 bytes with a 50 byte index,
    /// and a block for the output folder: kept, every file and the saved
    /// index; in place, the last unit done peaks with every file out and
    /// only its own 100 bytes of archive left.
    #[test]
    fn the_replay_counts_files_and_frees_units() {
        let listing = zip_like((0..3).map(|i| file(&format!("f{i}"), 10_240)).collect()).unwrap();
        let files = 4096 + 3 * (12_288 + ENTRY_RECORD);
        assert_eq!(listing.space_needed(false, 4096), (files, files as i128));
        let (peak, end) = listing.space_needed(true, 4096);
        assert_eq!(peak, files - 250);
        assert_eq!(end, files as i128 - 350);
    }

    /// The plan asks for the replay's peak and the run's own files, which
    /// are there from the start to the end: the saved index, the journal
    /// and the journal's temporary copy, each in whole blocks with its
    /// record. Kept or in place, the end leaves them out: they are gone by
    /// then.
    #[test]
    fn the_plan_counts_the_runs_own_files() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let listing = zip_like((0..3).map(|i| file(&format!("f{i}"), 10_240)).collect()).unwrap();
        let alloc = fsutil::Alloc::of(&out);
        let side = listing.side_files(&out, dir.path(), alloc);
        // A listing gives the journal room for a gzip point: its 32 KiB
        // window is 64 KiB of hex.
        assert!(
            side >= 3 * (alloc.block + ENTRY_RECORD) + 2 * 65_536,
            "{side}"
        );
        for keep in [true, false] {
            let plan = listing.plan(&out, dir.path(), 0, keep).unwrap();
            let (needs, end) = listing.space_needed(!keep, alloc);
            assert_eq!(plan.needed, needs + side);
            assert_eq!(plan.free_after, (plan.free as i128 - end).max(0) as u64);
        }
    }

    /// Issue 603: a file of one byte takes a whole block of the output's
    /// disk, whatever the block, and one of exactly two blocks takes two.
    #[test]
    fn every_file_takes_whole_blocks_of_the_disk() {
        let tiny = zip_like((0..2_000).map(|i| file(&format!("f{i}"), 1)).collect()).unwrap();
        for block in [4096, 65_536] {
            let (peak, _) = tiny.space_needed(false, block);
            assert!(peak >= 2_000 * block, "{block}: {peak}");
            let exact = zip_like(vec![file("f", 2 * block)]).unwrap();
            // The output folder, and the file with its record.
            assert_eq!(
                exact.space_needed(false, block).0,
                block + 2 * block + ENTRY_RECORD
            );
        }
    }

    /// Issue 603: each folder the run creates takes a block of its own, as
    /// a folder does on ext4, once however many files are in it.
    #[test]
    fn every_folder_takes_a_block() {
        let flat = zip_like((0..1_000).map(|i| file(&format!("f{i}"), 1)).collect()).unwrap();
        let nested = (0..1_000).map(|i| file(&format!("d{i}/f"), 1)).collect();
        let nested = zip_like(nested).unwrap();
        let shared = (0..1_000).map(|i| file(&format!("d/e/f{i}"), 1)).collect();
        let shared = zip_like(shared).unwrap();
        for block in [4096, 65_536] {
            let flat = flat.space_needed(false, block).0;
            assert_eq!(nested.space_needed(false, block).0, flat + 1_000 * block);
            assert_eq!(shared.space_needed(false, block).0, flat + 2 * block);
            // Folder entries of their own are not counted twice.
            let listed = zip_like(vec![
                entry("d", EntryKind::Dir),
                entry("d/e", EntryKind::Dir),
                file("d/e/f", 1),
            ])
            .unwrap();
            let one = zip_like(vec![file("f", 1)]).unwrap();
            assert_eq!(
                listed.space_needed(false, block).0,
                one.space_needed(false, block).0 + 2 * block
            );
        }
    }

    /// The pair measured on ext4 with 4 KiB blocks in issue 603: two stored
    /// ZIPs of 8,192 one-byte entries, 1,056,790 bytes each with the same
    /// offsets (a 57 byte local header and entry, and a 589,846 byte
    /// central directory), one named `group-00000-file-00000.txt` and the
    /// other `group-00000/file-00000.txt`. Both used to plan 33,087,545
    /// bytes. The nested one stopped after 6,010 files, and even crediting
    /// the whole ZIP and leaving out the output folder it needed 66,048,000:
    /// 8,192 blocks of files and 8,192 of folders, less the archive.
    #[test]
    fn the_nested_zip_from_issue_603_is_planned_for() {
        let pair = |sep: &str| {
            let units = (0..8_192u64)
                .map(|i| ListedUnit {
                    start: i * 57,
                    entries: vec![file(&format!("group-{i:05}{sep}file-{i:05}.txt"), 1)],
                })
                .collect();
            Listing::new(1_056_790, 8_192 * 57, units).unwrap()
        };
        let (flat, nested) = (pair("-"), pair("/"));
        let (flat, _) = flat.space_needed(true, 4096);
        let (nested, _) = nested.space_needed(true, 4096);
        assert!(flat >= 33_554_432 - 1_056_790, "flat plans {flat}");
        assert!(nested >= 66_048_000, "nested plans {nested}");
        assert_eq!(nested, flat + 8_192 * 4096);
    }

    /// The plan for a real folder counts in the blocks of its disk.
    #[test]
    fn the_plan_counts_the_blocks_of_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let block = fsutil::allocation_unit(&out);
        let n = 3_000;
        let flat = zip_like((0..n).map(|i| file(&format!("f{i}"), 1)).collect()).unwrap();
        let nested = zip_like((0..n).map(|i| file(&format!("d{i}/f"), 1)).collect()).unwrap();
        let flat = flat.plan(&out, dir.path(), 0, true).unwrap();
        let nested = nested.plan(&out, dir.path(), 0, true).unwrap();
        assert!(flat.needed >= n * block, "{} for {n} files", flat.needed);
        assert!(
            nested.needed >= flat.needed + n * block,
            "{} with folders, {} without",
            nested.needed,
            flat.needed
        );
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
