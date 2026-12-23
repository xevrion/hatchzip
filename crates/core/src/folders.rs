//! Folder permissions and modified times. Every file and link made inside a
//! folder changes its time, and a folder without write permission takes no
//! new files, so they are set once, at the very end, deepest folder first. A
//! ZIP or 7z folder entry's header can be freed long before then, so the list
//! is saved next to the journal before anything is extracted.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::archive::{Item, Kind, Unit};
use crate::{fsutil, platform};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    /// Seconds and nanoseconds from the Unix epoch, the seconds negative
    /// before 1970.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<(i64, u32)>,
}

impl Folder {
    pub(crate) fn from_item(item: &Item) -> Option<Self> {
        if item.kind != Kind::Dir || (item.mode.is_none() && item.mtime.is_none()) {
            return None;
        }
        Some(Self {
            path: item.path.clone(),
            mode: item.mode,
            mtime: item.mtime.map(to_epoch),
        })
    }
}

/// What the journal records about the saved list, so a resume uses only the
/// file this run wrote.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Saved {
    pub count: u64,
    pub crc: u32,
}

/// The folder entries of `units` that carry a mode or a time and that this
/// run creates in `out`. A folder already there is left as it is, like an
/// existing file, and may belong to someone else. A folder listed twice
/// takes its last entry in the archive, as a file does.
pub fn of(units: &[Unit], out: &Path) -> Vec<Folder> {
    // A job holds its units last first.
    let mut in_order: Vec<&Unit> = units.iter().collect();
    in_order.sort_by_key(|u| u.start);
    let mut folders: Vec<Folder> = Vec::new();
    let mut at: HashMap<&Path, usize> = HashMap::new();
    for item in in_order.into_iter().flat_map(|u| &u.items) {
        // An entry for the output folder itself, as `bsdtar` writes for
        // `.`, says nothing about a folder in it.
        if item.path.as_os_str().is_empty() {
            continue;
        }
        let Some(folder) = Folder::from_item(item) else {
            continue;
        };
        let created = matches!(
            fs::symlink_metadata(out.join(&item.path)),
            Err(e) if e.kind() == io::ErrorKind::NotFound
        );
        if !created {
            continue;
        }
        match at.get(item.path.as_path()) {
            Some(&i) => folders[i] = folder,
            None => {
                at.insert(&item.path, folders.len());
                folders.push(folder);
            }
        }
    }
    folders
}

/// Every folder, relative to the output, that the entries of `units` need:
/// their parents and the folder entries themselves, deepest first.
pub(crate) fn needed(units: &[Unit]) -> Vec<PathBuf> {
    let mut folders = std::collections::HashSet::new();
    for item in units.iter().flat_map(|u| &u.items) {
        let own = match item.kind {
            Kind::Dir => Some(item.path.as_path()),
            _ => item.path.parent(),
        };
        for dir in own.into_iter().flat_map(Path::ancestors) {
            if !dir.as_os_str().is_empty() {
                folders.insert(dir.to_path_buf());
            }
        }
    }
    let mut folders: Vec<PathBuf> = folders.into_iter().collect();
    folders.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    folders
}

/// The folders an extraction of `units` into `out` is about to create,
/// found before it creates any: the empty path when `out` itself is not
/// there yet, or else the highest folder of each branch inside it that is
/// not there. Every folder below one of them is the run's too. Anything
/// that is there, or can't be looked at, is someone else's; on a file
/// system that ignores case, a folder spelled differently counts as there.
pub(crate) fn made(units: &[Unit], out: &Path) -> Vec<PathBuf> {
    let missing =
        |p: &Path| matches!(fs::symlink_metadata(p), Err(e) if e.kind() == io::ErrorKind::NotFound);
    if missing(out) {
        return vec![PathBuf::new()];
    }
    let mut made: Vec<PathBuf> = Vec::new();
    let mut ours = std::collections::HashSet::new();
    // Shallowest first, so a folder's parent is decided before it is.
    for dir in needed(units).into_iter().rev() {
        let parent_ours = dir.parent().is_some_and(|p| ours.contains(p));
        if parent_ours {
            ours.insert(dir);
        } else if missing(&out.join(&dir)) {
            made.push(dir.clone());
            ours.insert(dir);
        }
    }
    made
}

/// Whether `dir`, relative to the output, is one of the folders [`made`]
/// recorded or below one. A recorded path that could point outside the
/// output is never taken.
pub(crate) fn is_made(dir: &Path, made: &[PathBuf]) -> bool {
    made.iter()
        .any(|m| m.components().all(|c| matches!(c, Component::Normal(_))) && dir.starts_with(m))
}

/// Writes `folders` to `path`. Nothing is written when there are none.
pub fn save(path: &Path, folders: &[Folder]) -> Result<Option<Saved>> {
    if folders.is_empty() {
        return Ok(None);
    }
    let bytes = serde_json::to_vec(folders)?;
    fsutil::write_atomic(path, &bytes)?;
    Ok(Some(Saved {
        count: folders.len() as u64,
        crc: crc32fast::hash(&bytes),
    }))
}

/// Reads the list [`save`] wrote. Each path is joined to the output folder,
/// so each must stay inside it.
pub fn load(path: &Path, saved: Saved) -> Result<Vec<Folder>> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mismatch = || anyhow!("{} does not match its journal", path.display());
    if crc32fast::hash(&bytes) != saved.crc {
        return Err(mismatch());
    }
    let folders: Vec<Folder> = serde_json::from_slice(&bytes).map_err(|_| mismatch())?;
    let inside = |p: &Path| {
        p.components().next().is_some() && p.components().all(|c| matches!(c, Component::Normal(_)))
    };
    if folders.len() as u64 != saved.count || !folders.iter().all(|f| inside(&f.path)) {
        return Err(mismatch());
    }
    Ok(folders)
}

/// Gives each folder in `out` its mode and time, deepest first, so setting
/// one never touches its parent's time again. A folder that is gone is
/// skipped; one reached through a link is refused. A mode or time the system
/// refuses to set is skipped too, and the folder keeps the one it has:
/// Android's shared storage refuses both on every folder (`EACCES`), and once
/// every file is out that must not leave the run unable to end. Returns the
/// folders that kept theirs that way, for [`refused_warning`].
pub fn apply(folders: &[Folder], out: &Path) -> Result<Vec<PathBuf>> {
    // The test suite stands in for such a file system:
    // `HATCHZIP_FOLDERS_REFUSED` refuses every mode and time.
    if crate::engine::test_knob("HATCHZIP_FOLDERS_REFUSED").is_some() {
        let denied = || Err(io::ErrorKind::PermissionDenied.into());
        return apply_with(folders, out, |_, _| denied(), |_, _| denied());
    }
    apply_with(folders, out, platform::apply_mode, File::set_modified)
}

/// What to say of the folders [`apply`] found the system refused, naming
/// the first few; `None` when there are none.
pub fn refused_warning(kept: &[PathBuf], out: &Path) -> Option<String> {
    const NAMED: usize = 3;
    let names = kept
        .iter()
        .take(NAMED)
        // The folder itself, as a pack's restore lists it, has no path.
        .map(|p| match p.as_os_str().is_empty() {
            true => "'.'".to_string(),
            false => format!("'{}'", p.display()),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let (folders, more) = match kept.len() {
        0 => return None,
        1 => ("1 folder".to_string(), String::new()),
        n if n <= NAMED => (format!("{n} folders"), String::new()),
        n => (format!("{n} folders"), format!(" and {} more", n - NAMED)),
    };
    Some(format!(
        "this system refused the archive's permissions or modified times for {folders} in {} \
         ({names}{more}), so they keep the default permissions and times",
        out.display()
    ))
}

fn apply_with(
    folders: &[Folder],
    out: &Path,
    set_mode: impl Fn(&File, Option<u32>) -> io::Result<()>,
    set_time: impl Fn(&File, SystemTime) -> io::Result<()>,
) -> Result<Vec<PathBuf>> {
    let failed = |f: &Folder, e: anyhow::Error| {
        anyhow!(
            "every file is extracted, but the permissions and time of folder '{}' could not be \
             set: {e:#}\nResolve the problem, then resume the extraction to set them",
            f.path.display()
        )
    };
    // A resume can find some of them set already, and a folder without read
    // or search permission can be neither opened nor looked into. Opened up
    // again shallowest first, each parent before what is inside it.
    let mut order: Vec<&Folder> = folders.iter().collect();
    order.sort_by_key(|f| f.path.components().count());
    for f in &order {
        unlock_one(f, out).map_err(|e| failed(f, e))?;
    }
    order.reverse();
    let mut kept = Vec::new();
    for f in order {
        if apply_one(f, out, &set_mode, &set_time).map_err(|e| failed(f, e))? {
            kept.push(f.path.clone());
        }
    }
    // Deepest first is the order they were set in, not one to read.
    kept.sort();
    Ok(kept)
}

/// The folder's path in `out`, or `None` if it is gone. Never follows a
/// link, the folder's own name included.
fn reach(f: &Folder, out: &Path) -> Result<Option<PathBuf>> {
    for p in f.path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        match fs::symlink_metadata(out.join(p)) {
            Ok(m) if m.is_symlink() => bail!("{} is a link", out.join(p).display()),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some(out.join(&f.path)))
}

fn unlock_one(f: &Folder, out: &Path) -> Result<()> {
    if let Some(path) = reach(f, out)? {
        platform::unlock_folder(&path)?;
    }
    Ok(())
}

/// True when the system refused the folder's mode or time and it kept its
/// own.
fn apply_one(
    f: &Folder,
    out: &Path,
    set_mode: &impl Fn(&File, Option<u32>) -> io::Result<()>,
    set_time: &impl Fn(&File, SystemTime) -> io::Result<()>,
) -> Result<bool> {
    let Some(path) = reach(f, out)? else {
        return Ok(false);
    };
    let dir = platform::open_folder_no_follow(&path)?;
    let refused = |r: io::Result<()>| match r {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(true),
        Err(e) => Err(e),
    };
    let mode_kept = refused(set_mode(&dir, f.mode))?;
    let time_kept = match f.mtime.and_then(from_epoch) {
        Some(t) => refused(set_time(&dir, t))?,
        None => false,
    };
    Ok(mode_kept || time_kept)
}

/// Seconds and nanoseconds from 1970, the seconds rounded down.
pub(crate) fn to_epoch(t: SystemTime) -> (i64, u32) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            match d.subsec_nanos() {
                // Wrapping, since 2^63 seconds before 1970 is `i64::MIN`,
                // which a tar header can give, and plain negation overflows.
                0 => ((d.as_secs() as i64).wrapping_neg(), 0),
                n => (-(d.as_secs() as i64) - 1, 1_000_000_000 - n),
            }
        }
    }
}

/// The time `secs` seconds and `nanos` nanoseconds from 1970, or `None` when
/// the system can't represent it.
pub(crate) fn from_epoch((secs, nanos): (i64, u32)) -> Option<SystemTime> {
    let base = if secs >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(secs as u64))?
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(secs.unsigned_abs()))?
    };
    base.checked_add(Duration::from_nanos(u64::from(nanos)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_before_1970_round_trip() {
        for t in [
            UNIX_EPOCH - Duration::from_secs(152_391_233),
            UNIX_EPOCH - Duration::new(5, 250_000_000),
            UNIX_EPOCH + Duration::new(1_700_000_000, 999),
            UNIX_EPOCH,
        ] {
            assert_eq!(from_epoch(to_epoch(t)), Some(t));
        }
    }

    /// The ends of what the system can hold, which a tar header can name.
    #[test]
    fn the_ends_of_i64_round_trip() {
        for secs in [i64::MIN, i64::MIN + 1, i64::MAX] {
            if let Some(t) = fsutil::from_epoch_secs(secs) {
                assert_eq!(to_epoch(t), (secs, 0), "{secs}");
                assert_eq!(from_epoch(to_epoch(t)), Some(t), "{secs}");
            }
        }
    }

    fn dir(path: &str, mtime: Option<i64>) -> Item {
        Item {
            path: PathBuf::from(path),
            size: 0,
            kind: Kind::Dir,
            mode: None,
            mtime: mtime.and_then(fsutil::from_epoch_secs),
        }
    }

    fn unit(start: u64, items: Vec<Item>) -> Unit {
        Unit {
            start,
            key: 0,
            items,
            encrypted: false,
        }
    }

    fn folder(path: &str, secs: i64) -> Folder {
        Folder {
            path: PathBuf::from(path),
            mode: None,
            mtime: Some((secs, 0)),
        }
    }

    fn modified(p: &Path) -> SystemTime {
        fs::symlink_metadata(p).unwrap().modified().unwrap()
    }

    #[test]
    fn of_lists_only_folders_this_run_creates() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path();
        fs::create_dir(out.join("there")).unwrap();
        let mut file = dir("file", Some(1));
        file.kind = Kind::File;
        // Last first, as a job holds them; `twice` is last in the archive at
        // offset 20.
        let units = [
            unit(20, vec![dir("twice", Some(3))]),
            unit(
                10,
                vec![
                    dir("new", Some(1)),
                    dir("there", Some(1)),
                    dir("bare", None),
                    file,
                    dir("twice", Some(2)),
                    dir("new/deeper", Some(4)),
                ],
            ),
        ];
        let got: Vec<(PathBuf, Option<(i64, u32)>)> = of(&units, out)
            .into_iter()
            .map(|f| (f.path, f.mtime))
            .collect();
        assert_eq!(
            got,
            [
                (PathBuf::from("new"), Some((1, 0))),
                (PathBuf::from("twice"), Some((3, 0))),
                (PathBuf::from("new/deeper"), Some((4, 0))),
            ]
        );
    }

    #[test]
    fn a_saved_list_loads_back_as_it_was() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("game.zip.hatchzip-folders");
        assert_eq!(save(&path, &[]).unwrap(), None);
        assert!(!path.exists());

        let folders = vec![
            folder("a", -152_391_233),
            Folder {
                path: PathBuf::from("a/b"),
                mode: Some(0o750),
                mtime: None,
            },
            Folder {
                path: PathBuf::from("c"),
                mode: Some(0o700),
                mtime: Some((1_700_000_000, 999)),
            },
        ];
        let saved = save(&path, &folders).unwrap().unwrap();
        assert_eq!(saved.count, 3);
        assert_eq!(load(&path, saved).unwrap(), folders);

        // Only the file this run wrote is used.
        let other = Saved {
            crc: saved.crc ^ 1,
            ..saved
        };
        assert!(load(&path, other).is_err());
        let fewer = Saved { count: 2, ..saved };
        assert!(load(&path, fewer).is_err());
    }

    /// Each path is joined to the output folder, so one that leaves it is
    /// refused even when the file matches its journal.
    #[test]
    fn a_saved_path_outside_out_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("list");
        let outside = std::env::temp_dir().join("x");
        for p in ["../x", "a/../../x", "", outside.to_str().unwrap()] {
            let f = Folder {
                path: PathBuf::from(p),
                mode: None,
                mtime: Some((1, 0)),
            };
            let saved = save(&path, &[f]).unwrap().unwrap();
            assert!(load(&path, saved).is_err(), "{p:?}");
        }
    }

    #[test]
    fn apply_sets_times_and_skips_a_folder_that_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path();
        fs::create_dir_all(out.join("a/b")).unwrap();
        let folders = [
            folder("a", 1_000_000_000),
            folder("a/b", 1_100_000_000),
            folder("gone", 1_200_000_000),
            folder("gone/deeper", 1_200_000_000),
        ];
        apply(&folders, out).unwrap();
        // Set deepest first, so `a` keeps its own time after `a/b` was set.
        assert_eq!(
            modified(&out.join("a")),
            fsutil::from_epoch_secs(1_000_000_000).unwrap()
        );
        assert_eq!(
            modified(&out.join("a/b")),
            fsutil::from_epoch_secs(1_100_000_000).unwrap()
        );
        assert!(!out.join("gone").exists());
    }

    /// A mode or time the system refuses, as Android's shared storage
    /// refuses both on every folder, is skipped and counted, and the rest is
    /// still set. Any other failure still stops it.
    #[test]
    fn apply_skips_what_the_system_refuses() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path();
        fs::create_dir_all(out.join("a/b")).unwrap();
        let with_mode = |path: &str, secs: i64| Folder {
            mode: Some(0o755),
            ..folder(path, secs)
        };
        let folders = [
            with_mode("a", 1_000_000_000),
            with_mode("a/b", 1_100_000_000),
        ];
        let denied = || Err(io::ErrorKind::PermissionDenied.into());
        let no_mode = |_: &File, _: Option<u32>| denied();
        let no_time = |_: &File, _: SystemTime| denied();

        // Mode refused: the times are still set.
        let kept = apply_with(&folders, out, no_mode, File::set_modified).unwrap();
        assert_eq!(kept, [PathBuf::from("a"), PathBuf::from("a/b")]);
        assert_eq!(
            modified(&out.join("a")),
            fsutil::from_epoch_secs(1_000_000_000).unwrap()
        );
        assert_eq!(
            modified(&out.join("a/b")),
            fsutil::from_epoch_secs(1_100_000_000).unwrap()
        );
        // Time refused: the modes are still set, to one no folder is made
        // with, so this shows it.
        let private = folders.clone().map(|f| Folder {
            mode: Some(0o700),
            ..f
        });
        assert_eq!(
            apply_with(&private, out, platform::apply_mode, no_time)
                .unwrap()
                .len(),
            2
        );
        #[cfg(unix)]
        for p in ["a", "a/b"] {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(out.join(p)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{p}");
        }
        // Both refused: nothing stops.
        assert_eq!(
            apply_with(&folders, out, no_mode, no_time).unwrap().len(),
            2
        );

        let broken = |_: &File, _: Option<u32>| Err(io::Error::other("disk gone"));
        assert!(apply_with(&folders, out, broken, File::set_modified).is_err());
        let broken_time = |_: &File, _: SystemTime| Err(io::Error::other("disk gone"));
        assert!(apply_with(&folders, out, platform::apply_mode, broken_time).is_err());
        assert!(apply(&folders, out).unwrap().is_empty());
    }

    #[test]
    fn the_warning_names_the_first_folders_it_refused() {
        let out = Path::new("/out");
        assert_eq!(refused_warning(&[], out), None);
        let one = refused_warning(&[PathBuf::from("a")], out).unwrap();
        assert!(one.contains("for 1 folder in /out ('a')"), "{one}");
        let names: Vec<PathBuf> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(PathBuf::from)
            .collect();
        let five = refused_warning(&names, out).unwrap();
        assert!(
            five.contains("5 folders in /out ('a', 'b', 'c' and 2 more)"),
            "{five}"
        );
        assert!(
            five.ends_with("so they keep the default permissions and times"),
            "{five}"
        );
    }

    /// A folder whose path passes through a link is refused, and what the
    /// link leads to outside `out` is left as it was. The folder's own name
    /// is not the link, so only the check on every part of the path stops
    /// it: opening without following looks at the last name alone.
    #[test]
    fn apply_refuses_a_folder_reached_through_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("out");
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir_all(elsewhere.join("inner")).unwrap();
        fs::create_dir(&out).unwrap();
        if platform::link_folder(&out.join("link"), &elsewhere).is_err() {
            eprintln!("skipped: this system won't make a folder link here");
            return;
        }
        let before = modified(&elsewhere.join("inner"));
        let e = apply(&[folder("link/inner", 1_000_000_000)], &out).unwrap_err();
        assert!(format!("{e:#}").contains("is a link"), "{e:#}");
        assert_eq!(modified(&elsewhere.join("inner")), before);
        // The link itself is refused as well.
        assert!(apply(&[folder("link", 1_000_000_000)], &out).is_err());
        assert_eq!(modified(&elsewhere.join("inner")), before);
    }
}
