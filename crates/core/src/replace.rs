//! Extracting over files that are already in the output folder.
//!
//! A resumed run deletes whatever sits at the paths of its uncommitted
//! entries, which is only safe because the run put it there. So before an
//! extraction that replaces files extracts anything, it moves every file at
//! the path of an entry into [`FOLDER`] inside the output, keeping its path.
//! A rename on the same filesystem takes no space and leaves the file whole,
//! so a restore can put it back. Only a completed extraction deletes them.
//!
//! The journal records `replace` before the first rename, and `moved` only
//! once every rename is flushed. Until then nothing is extracted, so a
//! resume deletes nothing at those paths and finishes the moves first.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::archive::Kind;
use crate::engine::{self, Job};
use crate::journal::Replace;
use crate::{fsutil, platform};

/// Where replaced files wait inside the output folder until the extraction
/// completes. An archive with an entry of this name at its root can't
/// replace files, or that entry would be extracted among them.
pub const FOLDER: &str = ".hatchzip-replaced";

/// What happens to each existing file an extraction finds at the path of
/// an entry. Every one not listed is replaced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Choices {
    /// Stay as they are. The archive's copy is extracted, then dropped.
    pub keep: Vec<PathBuf>,
    /// Stay as they are, with the archive's copy beside them under a new
    /// name, such as `report (2).pdf`.
    pub both: Vec<PathBuf>,
}

pub fn folder(out: &Path) -> PathBuf {
    out.join(FOLDER)
}

/// Files and links at the paths entries of `job` are extracted to, relative
/// to `out`. A folder at one of them is refused when the archive is opened.
pub(crate) fn found(job: &Job, out: &Path) -> Vec<PathBuf> {
    // Nothing can be under a folder that isn't there, and looking for every
    // entry below it costs a failing stat each on Windows.
    if !out.exists() {
        return Vec::new();
    }
    job.units
        .iter()
        .flat_map(|u| &u.items)
        .filter(|i| i.kind != Kind::Dir)
        .filter(|i| fs::symlink_metadata(out.join(&i.path)).is_ok_and(|m| !m.is_dir()))
        .map(|i| i.path.clone())
        .collect()
}

/// Refuses, before anything is touched, what would keep the files `found`
/// from being moved aside.
pub(crate) fn check(job: &Job, out: &Path, found: &[PathBuf]) -> Result<()> {
    check_with(job, out, found, false)
}

/// [`check`] for a run that may have made the folder itself already, as a
/// run in a shared folder that moves files aside whenever it finds them.
pub(crate) fn check_with(job: &Job, out: &Path, found: &[PathBuf], begun: bool) -> Result<()> {
    let named = |p: &Path| {
        p.components()
            .next()
            .is_some_and(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case(FOLDER))
    };
    if let Some(item) = job
        .units
        .iter()
        .flat_map(|u| &u.items)
        .find(|i| named(&i.path))
    {
        bail!(
            "the archive contains '{}', but HatchZip uses the name {FOLDER} for the files it \
             replaces, so existing files cannot be replaced in this extraction. Extract to an \
             empty folder instead. Nothing was modified",
            item.path.display()
        );
    }
    let aside = folder(out);
    if !begun && fs::symlink_metadata(&aside).is_ok() {
        bail!(
            "{} already exists, so existing files cannot be moved there. It may hold files \
             replaced by an earlier extraction; move its contents elsewhere, delete it, then try \
             again. Nothing was modified",
            platform::shown_path(&aside)
        );
    }
    for rel in found {
        if platform::path_len(&aside.join(rel)) > platform::MAX_PATH_LEN {
            bail!(
                "{} cannot be replaced: moving it into {} would make its path longer than this \
                 system allows. Nothing was modified. Extract to a folder with a shorter path",
                platform::shown_path(&out.join(rel)),
                platform::shown_path(&aside)
            );
        }
    }
    // The folder isn't there yet, so it will take after the output, which can
    // ignore case where a folder inside doesn't. The second of a pair would
    // fail to move, after the journal is written and the first has moved.
    if let Some((a, b)) = case_pair(found)
        && !engine::keeps_case_apart(out)
    {
        bail!(
            "'{}' and '{}' differ only in case, and {} is not known to keep such names apart, so \
             they cannot be moved aside to be replaced. Nothing was modified. Extract to an empty \
             folder or move them first",
            a.display(),
            b.display(),
            platform::shown_path(out)
        );
    }
    Ok(())
}

/// Two of `paths`, or of the folders they are in, that differ only in case.
/// Folders count here: merged in the folder of replaced files, what a restore
/// puts back would land in the wrong one.
fn case_pair(paths: &[PathBuf]) -> Option<(&Path, &Path)> {
    let mut names: Vec<(String, &Path)> = paths
        .iter()
        .flat_map(|p| p.ancestors())
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| (crate::fsutil::fold_name(&p.to_string_lossy()), p))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
        .windows(2)
        .find(|w| w[0].0 == w[1].0)
        .map(|w| (w[0].1, w[1].1))
}

/// Moves every file at the path of an entry of `job` into the folder, then
/// flushes the moves. A resume runs it again until the journal says it is
/// done; a file already moved is no longer at its path, so it moves once.
pub(crate) fn set_aside(job: &Job, out: &Path, flush_names: bool) -> Result<()> {
    let aside = folder(out);
    if let Err(e) = fs::create_dir(&aside)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e).with_context(|| format!("creating {}", platform::shown_path(&aside)));
    }
    if !fs::symlink_metadata(&aside).is_ok_and(|m| m.is_dir()) {
        bail!(
            "{} is not a folder, so existing files cannot be moved there. Nothing was extracted",
            platform::shown_path(&aside)
        );
    }
    for rel in found(job, out) {
        let from = out.join(&rel);
        let to = aside.join(&rel);
        // The open checked the way to every entry; this is the way into
        // the folder, which a crashed run left for anyone to change.
        if let Some(via) = engine::link_on_the_way(&aside, &rel) {
            bail!(
                "{} is a link, and {} would be moved through it. Nothing was extracted",
                platform::shown_path(&aside.join(via)),
                platform::shown_path(&from)
            );
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", platform::shown_path(parent)))?;
        }
        if fs::symlink_metadata(&to).is_ok() {
            bail!(
                "{} cannot be moved aside: {} already exists. Nothing was extracted",
                platform::shown_path(&from),
                platform::shown_path(&to)
            );
        }
        // A rename moves a link itself, never what it points to.
        platform::rename_flushed(&from, &to, flush_names).with_context(|| {
            format!(
                "moving {} to {}",
                platform::shown_path(&from),
                platform::shown_path(&to)
            )
        })?;
        engine::crash_point("set-aside");
    }
    let rels: Vec<&Path> = job
        .units
        .iter()
        .flat_map(|u| &u.items)
        .filter(|i| i.kind != Kind::Dir)
        .map(|i| i.path.as_path())
        .collect();
    flush(out, &rels)
}

/// Moves the files at `rels` into the folder and flushes the moves, for a
/// run in a shared folder. The journal lists every one of them before this
/// is called, so none is ever in the folder unlisted. Nothing is replaced:
/// a path that is taken in the folder is an error, with the file left where
/// it was.
pub(crate) fn move_aside(out: &Path, rels: &[PathBuf]) -> Result<()> {
    let aside = folder(out);
    if let Err(e) = fs::create_dir(&aside)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e).with_context(|| format!("creating {}", platform::shown_path(&aside)));
    }
    if !fs::symlink_metadata(&aside).is_ok_and(|m| m.is_dir()) {
        bail!(
            "{} is not a folder, so the files in the way cannot be moved there. Nothing was \
             extracted",
            platform::shown_path(&aside)
        );
    }
    for rel in rels {
        let from = out.join(rel);
        let to = aside.join(rel);
        if fs::symlink_metadata(&from).is_err() {
            continue;
        }
        if let Some(via) = engine::link_on_the_way(&aside, rel) {
            bail!(
                "{} is a link, and {} would be moved through it. Nothing was extracted",
                platform::shown_path(&aside.join(via)),
                platform::shown_path(&from)
            );
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", platform::shown_path(parent)))?;
        }
        match platform::rename_no_replace(&from, &to) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => bail!(
                "{} appeared again while the file that was there before waits in {} to be put \
                 back. Neither was changed. Move one of them somewhere else, then run the same \
                 command again",
                platform::shown_path(&from),
                platform::shown_path(&aside)
            ),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "moving {} to {}",
                        platform::shown_path(&from),
                        platform::shown_path(&to)
                    )
                });
            }
        }
        engine::crash_point("set-aside");
    }
    let rels: Vec<&Path> = rels.iter().map(PathBuf::as_path).collect();
    flush(out, &rels)
}

/// Whether two files hold the same bytes.
fn same_bytes(a: &Path, b: &Path) -> io::Result<bool> {
    use io::Read;
    let (ma, mb) = (fs::symlink_metadata(a)?, fs::symlink_metadata(b)?);
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return Ok(false);
    }
    let (mut fa, mut fb) = (fs::File::open(a)?, fs::File::open(b)?);
    let (mut ba, mut bb) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let n = fa.read(&mut ba)?;
        if n == 0 {
            return Ok(fb.read(&mut bb[..1])? == 0);
        }
        fb.read_exact(&mut bb[..n])?;
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
    }
}

/// Moves `from` to a name next to `to` that nothing has, replacing nothing.
fn move_beside(from: &Path, to: &Path) -> Result<()> {
    for _ in 0..16 {
        let beside = free_name(to);
        match platform::rename_no_replace(from, &beside) {
            Ok(()) => return Ok(()),
            // Taken since it was looked for.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "moving {} to {}",
                        platform::shown_path(from),
                        platform::shown_path(&beside)
                    )
                });
            }
        }
    }
    bail!(
        "no free name was found next to {}",
        platform::shown_path(to)
    )
}

/// [`settle`] in a folder the run shares with its person, where what is at
/// a path now may be a file of theirs: nothing is replaced unless it holds
/// the same bytes as what replaces it, and nothing is deleted.
fn settle_shared(out: &Path, r: &Replace) -> Result<()> {
    let aside = folder(out);
    let mut done: Vec<&Path> = Vec::new();
    for rel in r.keep.iter().chain(&r.both) {
        let from = aside.join(rel);
        if fs::symlink_metadata(&from).is_err() {
            continue;
        }
        let to = out.join(rel);
        if let Some(via) = engine::link_on_the_way(out, rel) {
            bail!(
                "{} could not be put back: {} is a link. It is kept in {}. Remove the link, then \
                 run the same command again",
                platform::shown_path(&to),
                platform::shown_path(&out.join(via)),
                platform::shown_path(&aside)
            );
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", platform::shown_path(parent)))?;
        }
        if fs::symlink_metadata(&to).is_ok() {
            // The file that waited is the one the folder had under this
            // name, so it gets the name back. What is there now is the
            // archive's copy, or that copy changed since, or something
            // new: it goes only when it is the same bytes.
            if same_bytes(&from, &to).unwrap_or(false) {
                platform::rename_flushed(&from, &to, true).with_context(|| {
                    format!(
                        "moving {} back to {}",
                        platform::shown_path(&from),
                        platform::shown_path(&to)
                    )
                })?;
                engine::crash_point("settle");
                done.push(rel);
                continue;
            }
            move_beside(&to, &to)?;
        }
        match platform::rename_no_replace(&from, &to) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => bail!(
                "{} could not be put back: something else took its name meanwhile. It is kept \
                 in {}. Run the same command again",
                platform::shown_path(&to),
                platform::shown_path(&aside)
            ),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "moving {} back to {}",
                        platform::shown_path(&from),
                        platform::shown_path(&to)
                    )
                });
            }
        }
        engine::crash_point("settle");
        done.push(rel);
    }
    flush(out, &done)
}

/// Removes the folder once nothing is left in it, for a run in a shared
/// folder, which deletes no file it finds there.
pub(crate) fn remove_emptied(out: &Path) -> Result<()> {
    fn prune(dir: &Path) -> io::Result<bool> {
        let mut empty = true;
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let is_dir = fs::symlink_metadata(&path)?.is_dir();
            if !(is_dir && prune(&path)?) {
                empty = false;
            }
        }
        if empty {
            fs::remove_dir(dir)?;
        }
        Ok(empty)
    }
    let aside = folder(out);
    match fs::symlink_metadata(&aside) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Ok(m) if !m.is_dir() => return Ok(()),
        _ => {}
    }
    if !prune(&aside).with_context(|| format!("removing {}", platform::shown_path(&aside)))? {
        bail!(
            "{} still holds files that were in the folder and could not be put back. Move them \
             where they belong, then run the same command again",
            platform::shown_path(&aside)
        );
    }
    Ok(())
}

/// Moves the files set aside back to their paths, for a restore. A file
/// whose path is taken stays in the folder, unless `over`: in place, what
/// was extracted there may be the only copy of that entry. Returns how many
/// stay; the folder is deleted when none do.
pub(crate) fn put_back(out: &Path, over: bool) -> Result<usize> {
    let aside = folder(out);
    if !fs::symlink_metadata(&aside).is_ok_and(|m| m.is_dir()) {
        return Ok(0);
    }
    let mut files = Vec::new();
    walk(&aside, &aside, &mut files)?;
    let mut stay = 0;
    for rel in &files {
        let from = aside.join(rel);
        let to = out.join(rel);
        if engine::link_on_the_way(out, rel).is_some() {
            stay += 1;
            continue;
        }
        match fs::symlink_metadata(&to) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Some(parent) = to.parent() {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("creating {}", platform::shown_path(parent)))?;
                }
            }
            Ok(m) if over && !m.is_dir() => {}
            _ => {
                stay += 1;
                continue;
            }
        }
        platform::rename_flushed(&from, &to, true).with_context(|| {
            format!(
                "moving {} back to {}",
                platform::shown_path(&from),
                platform::shown_path(&to)
            )
        })?;
    }
    let rels: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    flush(out, &rels)?;
    if stay == 0 {
        remove(out)?;
    }
    Ok(stay)
}

/// Once every entry is extracted, puts back the existing files the person
/// chose to keep: over what was extracted at their paths, or beside it with
/// the extracted copy renamed. Each step is a rename a rerun finds done or
/// not, so after a crash this runs again until it completes. Nothing is
/// deleted here; whatever can't go back stays in the folder with an error,
/// before [`remove`] could take it.
pub(crate) fn settle(out: &Path, r: &Replace, shared: bool) -> Result<()> {
    if shared {
        return settle_shared(out, r);
    }
    let aside = folder(out);
    let chosen = r.keep.iter().map(|p| (p, false));
    let mut done: Vec<&Path> = Vec::new();
    for (rel, both) in chosen.chain(r.both.iter().map(|p| (p, true))) {
        let from = aside.join(rel);
        if fs::symlink_metadata(&from).is_err() {
            // Put back by an earlier run that stopped before finishing.
            continue;
        }
        let to = out.join(rel);
        if let Some(via) = engine::link_on_the_way(out, rel) {
            bail!(
                "{} could not be put back: {} is a link. It is kept in {}. Remove the link, then \
                 resume the extraction to finish",
                platform::shown_path(&to),
                platform::shown_path(&out.join(via)),
                platform::shown_path(&aside)
            );
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", platform::shown_path(parent)))?;
        }
        if both && fs::symlink_metadata(&to).is_ok() {
            let beside = free_name(&to);
            platform::rename_flushed(&to, &beside, true).with_context(|| {
                format!(
                    "moving {} to {}",
                    platform::shown_path(&to),
                    platform::shown_path(&beside)
                )
            })?;
        }
        // A rename over the extracted file replaces it in one step.
        platform::rename_flushed(&from, &to, true).with_context(|| {
            format!(
                "moving {} back to {}",
                platform::shown_path(&from),
                platform::shown_path(&to)
            )
        })?;
        engine::crash_point("settle");
        done.push(rel);
    }
    flush(out, &done)
}

/// `report (2).pdf`, or the first such name not taken, beside `path`. The
/// number goes before the whole extension of a compressed tar or a numbered
/// part, `backup (2).tar.gz` and `game (2).7z.001`, since `backup.tar (2).gz`
/// would be read as a plain gzip file.
fn free_name(path: &Path) -> PathBuf {
    let (stem, ext) = split_extension(path.file_name().unwrap_or_default());
    let mut n = 2u64;
    loop {
        let mut name = stem.to_os_string();
        name.push(format!(" ({n})"));
        name.push(&ext);
        let candidate = path.with_file_name(name);
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
        n += 1;
    }
}

/// `name` split before its extension, which keeps `.tar.gz` and the like, and
/// a part number with the extension before it (`.7z.001`), whole. The
/// extension comes back with its leading dot, or empty.
fn split_extension(name: &OsStr) -> (&OsStr, OsString) {
    const COMPRESSED: [&str; 5] = ["gz", "bz2", "xz", "zst", "lz4"];
    let mut parts = Vec::new();
    let Some((mut rest, mut last)) = peel(name) else {
        return (name, OsString::new());
    };
    if last
        .to_str()
        .is_some_and(|e| e.bytes().all(|b| b.is_ascii_digit()))
        && let Some((inner, format)) = peel(rest)
    {
        parts.push(last);
        (rest, last) = (inner, format);
    }
    parts.push(last);
    let mut stem = rest;
    let compressed = last
        .to_str()
        .is_some_and(|e| COMPRESSED.iter().any(|c| e.eq_ignore_ascii_case(c)));
    if compressed
        && let Some((inner, tar)) = peel(stem)
        && tar.eq_ignore_ascii_case("tar")
    {
        parts.push(tar);
        stem = inner;
    }
    let mut ext = OsString::new();
    for part in parts.iter().rev() {
        ext.push(".");
        ext.push(part);
    }
    (stem, ext)
}

/// `name`'s stem and last extension. Like [`Path::extension`], a dotfile's
/// leading dot is part of the stem, not an extension.
fn peel(name: &OsStr) -> Option<(&OsStr, &OsStr)> {
    let p = Path::new(name);
    Some((p.file_stem()?, p.extension()?))
}

/// Whether the file at `rel` is still in the folder, waiting to go back.
pub(crate) fn set_aside_holds(out: &Path, rel: &Path) -> bool {
    fs::symlink_metadata(folder(out).join(rel)).is_ok()
}

/// Deletes the files set aside, once the extraction is complete.
pub(crate) fn remove(out: &Path) -> Result<()> {
    let aside = folder(out);
    // Never follows a link: one in the folder is removed, not its target.
    match fs::remove_dir_all(&aside) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", platform::shown_path(&aside)))
        }
        _ => Ok(()),
    }
}

/// The files and links under `dir`, relative to `root`.
fn walk(root: &Path, dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in
        fs::read_dir(dir).with_context(|| format!("reading {}", platform::shown_path(dir)))?
    {
        let path = entry?.path();
        if fs::symlink_metadata(&path)?.is_dir() {
            walk(root, &path, files)?;
        } else if let Ok(rel) = path.strip_prefix(root) {
            files.push(rel.to_path_buf());
        }
    }
    Ok(())
}

/// Makes the renames of `rels` between the output and the folder durable.
/// The journal is about to say they happened, and a resume that believed it
/// while a power cut had undone one would delete a file of the person's.
fn flush(out: &Path, rels: &[&Path]) -> Result<()> {
    platform::sync_batch(out).context("flushing moved files to disk")?;
    if !platform::SYNC_EACH_FILE {
        return Ok(());
    }
    let aside = folder(out);
    let mut dirs: HashSet<PathBuf> = HashSet::from([out.to_path_buf(), aside.clone()]);
    for rel in rels {
        for parent in rel.ancestors().skip(1) {
            dirs.insert(out.join(parent));
            dirs.insert(aside.join(parent));
        }
    }
    for d in dirs {
        if fs::symlink_metadata(&d).is_ok_and(|m| m.is_dir()) {
            fsutil::sync_dir(&d)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::{Duration, SystemTime};

    use ::zip::write::{SimpleFileOptions, ZipWriter};

    use super::*;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    fn pair(names: &[&str]) -> Option<(String, String)> {
        let p = paths(names);
        case_pair(&p).map(|(a, b)| {
            let mut v = [a, b].map(|p| p.to_string_lossy().replace('\\', "/"));
            v.sort();
            (v[0].clone(), v[1].clone())
        })
    }

    #[test]
    fn case_pair_finds_files_and_folders() {
        assert_eq!(pair(&["a.txt", "b.txt", "dir/c"]), None);
        assert_eq!(
            pair(&["Report.PDF", "x", "report.pdf"]),
            Some(("Report.PDF".into(), "report.pdf".into()))
        );
        assert_eq!(
            pair(&["Docs/a.txt", "docs/b.txt"]),
            Some(("Docs".into(), "docs".into()))
        );
    }

    #[test]
    fn case_pair_ignores_one_path_listed_twice_and_shared_folders() {
        assert_eq!(pair(&["x", "x"]), None);
        assert_eq!(pair(&["dir/a", "dir/b", "dir/sub/c"]), None);
        assert_eq!(pair(&[]), None);
    }

    #[test]
    fn free_name_skips_taken_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.pdf");
        assert_eq!(free_name(&path), dir.path().join("report (2).pdf"));
        fs::write(dir.path().join("report (2).pdf"), b"").unwrap();
        fs::create_dir(dir.path().join("report (3).pdf")).unwrap();
        assert_eq!(free_name(&path), dir.path().join("report (4).pdf"));
    }

    #[test]
    fn free_name_without_an_extension_and_for_dotfiles() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            free_name(&dir.path().join("notes")),
            dir.path().join("notes (2)")
        );
        assert_eq!(
            free_name(&dir.path().join(".bashrc")),
            dir.path().join(".bashrc (2)")
        );
        assert_eq!(
            free_name(&dir.path().join("sub").join("a.b.c")),
            dir.path().join("sub").join("a.b (2).c")
        );
    }

    #[test]
    fn free_name_keeps_compound_extensions_whole() {
        let dir = tempfile::tempdir().unwrap();
        for (name, free) in [
            ("backup.tar.gz", "backup (2).tar.gz"),
            ("backup.tar.xz", "backup (2).tar.xz"),
            ("backup.tar.zst", "backup (2).tar.zst"),
            ("backup.tar.bz2", "backup (2).tar.bz2"),
            ("backup.tar.lz4", "backup (2).tar.lz4"),
            ("Backup.TAR.GZ", "Backup (2).TAR.GZ"),
            ("game.7z.001", "game (2).7z.001"),
            ("game.zip.001", "game (2).zip.001"),
            ("game.tar.gz.001", "game (2).tar.gz.001"),
            ("v1.2.tar.gz", "v1.2 (2).tar.gz"),
            ("notes.gz", "notes (2).gz"),
            ("plain.tar", "plain (2).tar"),
            ("photo.001", "photo (2).001"),
            ("data.old.xz", "data.old (2).xz"),
            (".config.tar.gz", ".config (2).tar.gz"),
            (".tar.gz", ".tar (2).gz"),
            ("noext", "noext (2)"),
        ] {
            assert_eq!(
                free_name(&dir.path().join(name)),
                dir.path().join(free),
                "{name}"
            );
        }
        fs::write(dir.path().join("backup (2).tar.gz"), b"").unwrap();
        assert_eq!(
            free_name(&dir.path().join("backup.tar.gz")),
            dir.path().join("backup (3).tar.gz")
        );
    }

    #[test]
    fn same_bytes_compares_contents() {
        let dir = tempfile::tempdir().unwrap();
        let f = |name: &str, bytes: &[u8]| {
            let p = dir.path().join(name);
            fs::write(&p, bytes).unwrap();
            p
        };
        // Longer than one read, differing only in the last byte.
        let mut long = vec![7u8; (1 << 16) + 10];
        let a = f("a", &long);
        let b = f("b", &long);
        *long.last_mut().unwrap() = 8;
        let c = f("c", &long);
        let short = f("short", &long[..100]);
        let empty = f("empty", b"");
        let empty2 = f("empty2", b"");
        assert!(same_bytes(&a, &b).unwrap());
        assert!(!same_bytes(&a, &c).unwrap());
        assert!(!same_bytes(&a, &short).unwrap());
        assert!(same_bytes(&empty, &empty2).unwrap());
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        assert!(!same_bytes(&a, &sub).unwrap());
        assert!(same_bytes(&a, &dir.path().join("missing")).is_err());
    }

    #[test]
    fn remove_emptied_with_no_folder_is_fine() {
        let out = tempfile::tempdir().unwrap();
        remove_emptied(out.path()).unwrap();
    }

    #[test]
    fn remove_emptied_removes_nested_empty_folders() {
        let out = tempfile::tempdir().unwrap();
        let aside = folder(out.path());
        fs::create_dir_all(aside.join("a/b/c")).unwrap();
        fs::create_dir_all(aside.join("d")).unwrap();
        remove_emptied(out.path()).unwrap();
        assert!(fs::symlink_metadata(&aside).is_err());
    }

    #[test]
    fn remove_emptied_never_removes_a_file() {
        let out = tempfile::tempdir().unwrap();
        let aside = folder(out.path());
        fs::create_dir_all(aside.join("a/b")).unwrap();
        fs::create_dir_all(aside.join("empty/inner")).unwrap();
        fs::write(aside.join("a/b/kept.txt"), b"mine").unwrap();
        assert!(remove_emptied(out.path()).is_err());
        assert_eq!(fs::read(aside.join("a/b/kept.txt")).unwrap(), b"mine");
        // Only the folders with nothing in them went.
        assert!(fs::symlink_metadata(aside.join("empty")).is_err());
    }

    fn sample_zip(dir: &Path) -> PathBuf {
        let path = dir.join("in.zip");
        let mut w = ZipWriter::new(fs::File::create(&path).unwrap());
        let opts =
            SimpleFileOptions::default().compression_method(::zip::CompressionMethod::Stored);
        for name in ["top.txt", "sub/deep.bin", "new.txt"] {
            w.start_file(name, opts).unwrap();
            w.write_all(b"from the archive").unwrap();
        }
        w.add_directory("sub/", opts).unwrap();
        w.finish().unwrap();
        path
    }

    fn existing(out: &Path, rel: &str, bytes: &[u8], mtime: SystemTime) {
        let p = out.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, bytes).unwrap();
        fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }

    fn mtime(p: &Path) -> SystemTime {
        fs::symlink_metadata(p).unwrap().modified().unwrap()
    }

    #[test]
    fn set_aside_then_put_back_restores_contents_and_times() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = sample_zip(tmp.path());
        let out = tmp.path().join("out");
        let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
        existing(&out, "top.txt", b"mine, top", when);
        existing(
            &out,
            "sub/deep.bin",
            b"mine, deep",
            when + Duration::from_secs(60),
        );
        existing(&out, "unrelated.txt", b"not in the archive", when);

        let job = engine::Job::open(&archive, false, None, Default::default()).unwrap();
        let mut found = found(&job, &out);
        found.sort();
        assert_eq!(found, paths(&["sub/deep.bin", "top.txt"]));
        check(&job, &out, &found).unwrap();

        set_aside(&job, &out, true).unwrap();
        let aside = folder(&out);
        assert!(fs::symlink_metadata(out.join("top.txt")).is_err());
        assert!(fs::symlink_metadata(out.join("sub/deep.bin")).is_err());
        assert_eq!(fs::read(aside.join("top.txt")).unwrap(), b"mine, top");
        assert_eq!(fs::read(aside.join("sub/deep.bin")).unwrap(), b"mine, deep");
        assert!(set_aside_holds(&out, Path::new("top.txt")));
        assert!(!set_aside_holds(&out, Path::new("new.txt")));
        assert_eq!(
            fs::read(out.join("unrelated.txt")).unwrap(),
            b"not in the archive"
        );
        // A second run, as a resume does, finds nothing left to move.
        set_aside(&job, &out, true).unwrap();
        assert_eq!(fs::read(aside.join("top.txt")).unwrap(), b"mine, top");

        assert_eq!(put_back(&out, false).unwrap(), 0);
        assert!(fs::symlink_metadata(&aside).is_err());
        assert_eq!(fs::read(out.join("top.txt")).unwrap(), b"mine, top");
        assert_eq!(fs::read(out.join("sub/deep.bin")).unwrap(), b"mine, deep");
        assert_eq!(mtime(&out.join("top.txt")), when);
        assert_eq!(
            mtime(&out.join("sub/deep.bin")),
            when + Duration::from_secs(60)
        );
    }

    #[test]
    fn put_back_leaves_a_file_whose_path_is_taken() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = sample_zip(tmp.path());
        let out = tmp.path().join("out");
        let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
        existing(&out, "top.txt", b"mine", when);
        let job = engine::Job::open(&archive, false, None, Default::default()).unwrap();
        set_aside(&job, &out, true).unwrap();
        fs::write(out.join("top.txt"), b"extracted").unwrap();

        assert_eq!(put_back(&out, false).unwrap(), 1);
        assert_eq!(fs::read(out.join("top.txt")).unwrap(), b"extracted");
        assert_eq!(fs::read(folder(&out).join("top.txt")).unwrap(), b"mine");

        assert_eq!(put_back(&out, true).unwrap(), 0);
        assert_eq!(fs::read(out.join("top.txt")).unwrap(), b"mine");
        assert!(fs::symlink_metadata(folder(&out)).is_err());
    }
}
