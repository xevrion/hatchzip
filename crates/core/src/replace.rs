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

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::archive::Kind;
use crate::engine::{self, Job};
use crate::journal::Replace;
use crate::one_line;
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

pub(crate) type SkipOutputs = std::collections::BTreeMap<PathBuf, SkipOutput>;

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct SkipOutput {
    file: crate::ownership::Created,
    hash: [u8; 32],
}

impl SkipOutput {
    pub(crate) fn record(path: &Path, expected: Option<[u8; 32]>) -> Result<Self> {
        let file = crate::ownership::Created::finished(platform::path_identity(path)?);
        // A published RAR reference can already have been edited on retry.
        // Its target digest was saved before publication.
        let hash = match expected {
            Some(hash) => hash,
            None => Self::hash(path)?,
        };
        file.check_finished(path)?;
        Ok(Self { file, hash })
    }

    // An editor can restore the timestamp after a same-length write.
    fn hash(path: &Path) -> Result<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let meta = fs::symlink_metadata(path)?;
        if meta.is_symlink() {
            return Ok(Sha256::digest(fs::read_link(path)?.as_os_str().as_encoded_bytes()).into());
        }
        if !meta.is_file() {
            bail!("expected a regular file or link");
        }
        let mut file = engine::open_compared(path, false)?
            .0
            .with_context(|| format!("cannot read {}", path.display()))?;
        engine::hash_file(&mut file, path)
    }

    fn matches(&self, path: &Path) -> bool {
        self.file.check_finished(path).is_ok()
            && Self::hash(path).is_ok_and(|hash| hash == self.hash)
            && self.file.check_finished(path).is_ok()
    }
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
            one_line(a),
            one_line(b),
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
pub(crate) fn set_aside(
    job: &Job,
    out: &Path,
    flush_names: bool,
    merging: Option<&[PathBuf]>,
) -> Result<()> {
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
    // On a volume that ignores case, the file at an entry's path may be
    // spelt otherwise: the archive's `b.txt` finds the person's `B.TXT`. It
    // waits under its own name, which the folder still finds by the entry's,
    // so that [`settle`] can give that name back. A folder that keeps case
    // apart would not find it, so there it waits under the entry's name.
    let own_names = platform::ignores_case(&aside);
    let mut names = Names::default();
    let allowed = merging.map(|paths| paths.iter().collect::<HashSet<_>>());
    for rel in found(job, out) {
        if allowed.as_ref().is_some_and(|paths| !paths.contains(&rel)) {
            bail!(
                "{} appeared after the space check. Move it away and resume extraction",
                platform::shown_path(&out.join(rel))
            );
        }
        let from = out.join(&rel);
        let to = match own_names {
            true => aside.join(&rel).with_file_name(names.on_disk(&from)),
            false => aside.join(&rel),
        };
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
        // A saved name can be taken after the check above.
        let moved = if merging.is_some() {
            engine::appear(&to);
            platform::rename_no_replace(&from, &to)
        } else {
            platform::rename_flushed(&from, &to, flush_names)
        };
        moved.with_context(|| {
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
    compare_files(a, b, || {})
}

fn compare_files(a: &Path, b: &Path, compared: impl FnOnce()) -> io::Result<bool> {
    use io::Read;
    let (ma, mb) = (fs::symlink_metadata(a)?, fs::symlink_metadata(b)?);
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return Ok(false);
    }
    let (mut fa, mut fb) = (
        platform::open_read_no_follow(a)?,
        platform::open_read_no_follow(b)?,
    );
    let first = platform::file_identity(&fa)?;
    let second = platform::file_identity(&fb)?;
    if first.size != second.size {
        return Ok(false);
    }
    let (mut ba, mut bb) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let n = fa.read(&mut ba)?;
        if n == 0 {
            if fb.read(&mut bb[..1])? != 0 {
                return Ok(false);
            }
            // A path may now name a different file even though the open
            // handles still read the same bytes. Keep both if either changed.
            compared();
            return Ok(
                platform::path_identity(a)? == first && platform::path_identity(b)? == second
            );
        }
        fb.read_exact(&mut bb[..n])?;
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
    }
}

/// Moves `from` to a name next to `to` that nothing has, replacing nothing,
/// and returns that name.
fn move_beside(from: &Path, to: &Path) -> Result<PathBuf> {
    move_beside_avoiding(from, to, |_| false)
}

/// [`move_beside`] to no name `avoid` holds.
fn move_beside_avoiding(from: &Path, to: &Path, avoid: impl Fn(&Path) -> bool) -> Result<PathBuf> {
    for _ in 0..16 {
        let beside = free_name_avoiding(to, &avoid)?;
        match platform::rename_no_replace(from, &beside) {
            Ok(()) => return Ok(beside),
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
fn settle_shared(out: &Path, r: &Replace) -> Result<Vec<Beside>> {
    let aside = folder(out);
    let mut done: Vec<&Path> = Vec::new();
    let mut moved = Vec::new();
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
            let beside = move_beside(&to, &to)?;
            moved.push(beside_of(out, rel, &beside));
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
    flush(out, &done)?;
    Ok(moved)
}

/// An archive's copy that [`settle`] renamed to make room for a file of the
/// person's, both relative to the output folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Beside {
    /// The entry's path, where the person's file is now.
    pub entry: PathBuf,
    /// Where the archive's copy went, such as `report (2).pdf`.
    pub beside: PathBuf,
}

fn beside_of(out: &Path, rel: &Path, beside: &Path) -> Beside {
    Beside {
        entry: rel.to_path_buf(),
        beside: beside.strip_prefix(out).unwrap_or(beside).to_path_buf(),
    }
}

/// A run may find files it never put aside.
/// Remove only folders that end empty and report anything left.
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
            "{} still holds files. Move them somewhere safe outside the output folder \
             without overwriting any extracted files, then run the same command again",
            platform::shown_path(&aside)
        );
    }
    Ok(())
}

/// Moves the files set aside back to their paths, for a restore. A file
/// whose path is taken stays in the folder, unless `over` says what is
/// there may go: in place, what was extracted there may be the only copy
/// of that entry, and in a kept run it may have changed since. Returns how
/// many stay; the folder is deleted when none do.
pub(crate) fn put_back(out: &Path, over: Option<&dyn Fn(&Path) -> bool>) -> Result<usize> {
    let aside = folder(out);
    if !fs::symlink_metadata(&aside).is_ok_and(|m| m.is_dir()) {
        return Ok(0);
    }
    let mut files = Vec::new();
    walk(&aside, &aside, &mut files)?;
    let mut names = Names::default();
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
            Ok(m) if !m.is_dir() && over.is_some_and(|ours| ours(&to)) => {
                // The file waits under its own name, and what was extracted
                // at its path may be spelt otherwise: `B.TXT` over the
                // archive's `b.txt`. A rename over it would keep `b.txt` on
                // APFS, so the extracted copy, which the archive still
                // holds, goes first. The person's file is still in the
                // folder until the rename below, so a crash between loses
                // nothing.
                if Some(names.on_disk(&to).as_os_str()) != to.file_name() {
                    fs::remove_file(&to)
                        .with_context(|| format!("removing {}", platform::shown_path(&to)))?;
                    engine::crash_point("put-back");
                }
            }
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
        engine::crash_point("put-back");
    }
    let rels: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    flush(out, &rels)?;
    if stay == 0 {
        remove_emptied(out)?;
    }
    Ok(stay)
}

/// The files in the folder whose paths in `out` are taken, relative to
/// `out`: those a restore of a kept archive could not compare with the
/// archive, and so leaves aside.
pub(crate) fn occupied(out: &Path) -> Result<Vec<PathBuf>> {
    let aside = folder(out);
    if !fs::symlink_metadata(&aside).is_ok_and(|m| m.is_dir()) {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    walk(&aside, &aside, &mut files)?;
    files.retain(|rel| fs::symlink_metadata(out.join(rel)).is_ok_and(|m| !m.is_dir()));
    Ok(files)
}

/// For a restore that leaves what was extracted where it is: puts back each
/// file the person chose to keep ("Skip" or "Keep both") whose path a file
/// extracted holds, after moving that file beside it under a free name, as
/// a completed "Keep both" does. What was extracted may be the only copy of
/// its entry, so nothing is removed. `left` says whether a path, relative to
/// `out`, is an entry still in the archive: a later run extracts it there,
/// so no copy is moved to it. Each step is a rename a rerun finds done or
/// not. A file that can't go back this way is left for [`put_back`].
///
/// Returns where each copy went.
pub(crate) fn put_back_chosen(
    out: &Path,
    r: &Replace,
    left: &dyn Fn(&Path) -> bool,
) -> Result<Vec<Beside>> {
    let aside = folder(out);
    let mut names = Names::default();
    let mut done: Vec<&Path> = Vec::new();
    let mut moved = Vec::new();
    for rel in r.keep.iter().chain(&r.both) {
        let from = aside.join(rel);
        let entry = out.join(rel);
        if fs::symlink_metadata(&from).is_err()
            || engine::link_on_the_way(out, rel).is_some()
            || !fs::symlink_metadata(&entry).is_ok_and(|m| !m.is_dir())
        {
            continue;
        }
        // Under the name it had, which may differ in case from the entry's.
        let to = entry.with_file_name(names.on_disk(&from));
        let beside = move_beside_avoiding(&entry, &entry, |p| p.strip_prefix(out).is_ok_and(left))?;
        moved.push(beside_of(out, rel, &beside));
        engine::crash_point("put-back");
        match platform::rename_no_replace(&from, &to) {
            Ok(()) => done.push(rel),
            // Taken since: it stays in the folder, and [`put_back`] counts it.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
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
        engine::crash_point("put-back");
    }
    flush(out, &done)?;
    Ok(moved)
}

/// Claim the extracted file under a fresh name before comparing it. Never
/// unlink or replace the public name, even for an exact match. If interrupted,
/// the journal identifies the copy before and after the original goes back.
fn merge_entry(
    from: &Path,
    entry: &Path,
    to: &Path,
    record: Option<crate::ownership::Created>,
    copy: &Path,
    before_publish: impl FnOnce(&Path),
) -> Result<Option<PathBuf>> {
    let dir = from.parent().context("missing folder for the saved file")?;
    let name = copy
        .file_name()
        .and_then(|s| s.to_str())
        .context("missing temporary name")?;
    let staged = fs::symlink_metadata(copy).is_ok();
    if staged {
        record
            .context("missing extraction record for the staged file")?
            .at(copy)?;
    }
    if !staged && fs::symlink_metadata(from).is_ok() {
        if let Some(record) = record
            && fs::symlink_metadata(entry).is_ok()
        {
            record.at(entry)?;
        }
        let claimed = match platform::rename_no_replace(entry, copy) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("moving {} aside", platform::shown_path(entry)));
            }
        };
        if !claimed {
            platform::rename_no_replace(from, to)?;
            return Ok(None);
        }
    }
    engine::crash_point("merge-claimed");
    if fs::symlink_metadata(from).is_ok() {
        before_publish(to);
        if let Err(e) = platform::rename_no_replace(from, to) {
            move_beside(copy, entry)?;
            return Err(e).with_context(|| {
                format!(
                    "putting {} back at {}. Check the destination and resume extraction",
                    platform::shown_path(from),
                    platform::shown_path(to)
                )
            });
        }
    }
    engine::crash_point("merge-published");
    // Compare after publication so a change to either file while stopped
    // or during the moves always gets a separate copy.
    if let Some(record) = record
        && let Ok(id) = record.at(copy)
        && same_bytes(to, copy).unwrap_or(false)
        && platform::remove_same(dir, name, &id).unwrap_or(false)
    {
        return Ok(None);
    }
    move_beside(copy, entry).map(Some)
}

/// Once every entry is extracted, puts back the existing files the person
/// chose to keep: over what was extracted at their paths, or beside it with
/// the extracted copy renamed. Each step is a rename a rerun finds done or
/// not, so after a crash this runs again until it completes. A merge drops
/// only a verified duplicate through [`merge_entry`]. Otherwise "Skip" drops
/// the extracted copy. Whatever cannot go back stays aside with an error.
///
/// Returns the archive's copies it renamed. One renamed by an earlier run
/// that stopped before finishing is not among them.
pub(crate) fn settle(
    out: &Path,
    r: &Replace,
    shared: bool,
    owned: &crate::ownership::Files,
    settling: &crate::ownership::Staging,
    outputs: &SkipOutputs,
) -> Result<Vec<Beside>> {
    settle_with(out, r, shared, owned, settling, outputs, |_| {})
}

fn settle_with(
    out: &Path,
    r: &Replace,
    shared: bool,
    owned: &crate::ownership::Files,
    settling: &crate::ownership::Staging,
    outputs: &SkipOutputs,
    before_publish: impl Fn(&Path),
) -> Result<Vec<Beside>> {
    if shared {
        return settle_shared(out, r);
    }
    let aside = folder(out);
    let mut names = Names::default();
    let chosen = r.keep.iter().map(|p| (p, false));
    let mut done: Vec<&Path> = Vec::new();
    let mut moved = Vec::new();
    for (rel, both) in chosen.chain(r.both.iter().map(|p| (p, true))) {
        let from = aside.join(rel);
        let copy = settling
            .get(rel)
            .map(|&nonce| crate::ownership::stage_path(&from, nonce));
        if fs::symlink_metadata(&from).is_err()
            && copy
                .as_ref()
                .is_none_or(|p| fs::symlink_metadata(p).is_err())
        {
            // Put back by an earlier run that stopped before finishing.
            continue;
        }
        // The file goes back under the name it had, which [`set_aside`]
        // kept and which may differ in case from the entry's. A journal
        // from before that has it under the entry's name.
        let entry = out.join(rel);
        let to = entry.with_file_name(names.on_disk(&from));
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
        if r.merge {
            if let Some(beside) = merge_entry(
                &from,
                &entry,
                &to,
                owned.get(rel).copied(),
                copy.as_deref().context("missing merge reservation")?,
                &before_publish,
            )? {
                moved.push(beside_of(out, rel, &beside));
            }
            engine::crash_point("settle");
            done.push(rel);
            continue;
        }
        let present = match fs::symlink_metadata(&entry) {
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "checking {} before restoring {}",
                        entry.display(),
                        from.display()
                    )
                });
            }
        };
        if present && both {
            let beside = move_beside(&entry, &entry)?;
            moved.push(beside_of(out, rel, &beside));
        } else if present {
            // A missing record (including an old journal) cannot authorize
            // dropping whatever is now at this name.
            if !outputs.get(rel).is_some_and(|file| file.matches(&entry)) {
                bail!(
                    "Cannot verify {} as the unchanged extracted file. The original is in {}. Move the current file to a safe location, then resume extraction",
                    platform::shown_path(&entry),
                    platform::shown_path(&from)
                );
            }
            if to != entry {
                // A rename over a different spelling keeps the extracted
                // spelling on APFS. The original stays safe until the rename.
                fs::remove_file(&entry)
                    .with_context(|| format!("removing {}", platform::shown_path(&entry)))?;
            }
        }
        let restored = if present && !both && to == entry {
            platform::rename_flushed(&from, &to, true)
        } else {
            platform::rename_no_replace(&from, &to)
        };
        restored.with_context(|| {
            format!(
                "moving {} back to {}",
                platform::shown_path(&from),
                platform::shown_path(&to)
            )
        })?;
        engine::crash_point("settle");
        done.push(rel);
    }
    flush(out, &done)?;
    Ok(moved)
}

/// `out.join(rel)` with the name the file there has on disk, for messages:
/// on a volume that ignores case, the file found at the path of the
/// archive's `b.txt` may be the person's `B.TXT`.
pub fn on_disk(out: &Path, rel: &Path) -> PathBuf {
    let path = out.join(rel);
    match path.file_name() {
        Some(_) => path.with_file_name(Names::default().on_disk(&path)),
        None => path,
    }
}

/// The names in folders, each folder read once.
#[derive(Default)]
struct Names(HashMap<PathBuf, Listing>);

#[derive(Default)]
struct Listing {
    exact: HashSet<OsString>,
    /// By [`fsutil::fold_name`]; `None` where two names fold alike.
    folded: HashMap<String, Option<OsString>>,
}

impl Names {
    /// The name the file at `path` has in its folder. A folder that ignores
    /// case finds a file by a name spelt otherwise than its own. Falls back
    /// to `path`'s name when the folder can't be read, or no one name in it
    /// matches and is the very file `path` opens.
    fn on_disk(&mut self, path: &Path) -> OsString {
        let name = path.file_name().unwrap_or_default();
        let dir = path.parent().unwrap_or(Path::new(""));
        let listing = self.0.entry(dir.to_path_buf()).or_insert_with(|| {
            let mut l = Listing::default();
            let read = if dir.as_os_str().is_empty() {
                fs::read_dir(".")
            } else {
                fs::read_dir(dir)
            };
            for n in read.into_iter().flatten().flatten().map(|e| e.file_name()) {
                if let Some(s) = n.to_str() {
                    l.folded
                        .entry(fsutil::fold_name(s))
                        .and_modify(|v| *v = None)
                        .or_insert_with(|| Some(n.clone()));
                }
                l.exact.insert(n);
            }
            l
        });
        if listing.exact.contains(name) {
            return name.to_os_string();
        }
        // `fold_name` is not how every volume compares names. A name it
        // matches that is another file would have the file set aside take
        // that file's name, and be put back over it.
        let id = |p: &Path| platform::path_identity(p).ok().map(|i| (i.volume, i.file));
        name.to_str()
            .and_then(|s| listing.folded.get(&fsutil::fold_name(s)).cloned().flatten())
            .filter(|real| id(path).is_some_and(|x| Some(x) == id(&dir.join(real))))
            .unwrap_or_else(|| name.to_os_string())
    }
}

/// `report (2).pdf`, or the first such name not taken, beside `path`. The
/// number goes before the whole extension of a compressed tar or a numbered
/// part, `backup (2).tar.gz` and `game (2).7z.001`, since `backup.tar (2).gz`
/// would be read as a plain gzip file.
#[cfg(test)]
fn free_name(path: &Path) -> Result<PathBuf> {
    free_name_avoiding(path, |_| false)
}

fn trim_to_units(s: &str, max: usize) -> &str {
    let mut used = 0;
    let mut end = 0;
    let mut buf = [0u8; 4];
    for (i, ch) in s.char_indices() {
        let len = platform::name_len(OsStr::new(ch.encode_utf8(&mut buf)));
        if used + len > max {
            break;
        }
        used += len;
        end = i + ch.len_utf8();
    }
    &s[..end]
}

/// [`free_name`], also passing over the names `avoid` holds.
fn free_name_avoiding(path: &Path, avoid: impl Fn(&Path) -> bool) -> Result<PathBuf> {
    let base_len = platform::path_len(path)
        .saturating_sub(platform::name_len(path.file_name().unwrap_or_default()));
    let max_name = 255usize.min(platform::MAX_PATH_LEN.saturating_sub(base_len));
    free_name_with_limit(path, max_name, avoid)
}

fn free_name_with_limit(
    path: &Path,
    max_name: usize,
    avoid: impl Fn(&Path) -> bool,
) -> Result<PathBuf> {
    let (stem, ext) = split_extension(path.file_name().unwrap_or_default());
    let stem_units = platform::name_len(stem);
    let ext_units = platform::name_len(&ext);
    let mut n = 2u64;
    loop {
        let suffix = format!(" ({n})");
        let suffix_units = suffix.len();
        let mut name = OsString::new();
        if stem_units + suffix_units + ext_units <= max_name {
            name.push(stem);
            name.push(&suffix);
            name.push(&ext);
        } else if let (Some(stem_s), Some(ext_s)) = (stem.to_str(), ext.to_str()) {
            if ext_units + suffix_units < max_name {
                name.push(trim_to_units(stem_s, max_name - ext_units - suffix_units));
                name.push(&suffix);
                name.push(ext_s);
            } else if suffix_units < max_name {
                let joined = format!("{stem_s}{ext_s}");
                name.push(trim_to_units(&joined, max_name - suffix_units));
                name.push(&suffix);
            } else {
                name.push(stem);
                name.push(&suffix);
                name.push(&ext);
            }
        } else {
            name.push(stem);
            name.push(&suffix);
            name.push(&ext);
        }
        let candidate = path.with_file_name(name);
        match fs::symlink_metadata(&candidate) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !avoid(&candidate) {
                    return Ok(candidate);
                }
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("checking {}", platform::shown_path(&candidate)));
            }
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

/// Nothing was extracted at these names. Even under --replace the
/// originals belong back in the output, unless someone got there first.
pub(crate) fn return_skipped(
    out: &Path,
    skipped: &std::collections::BTreeSet<PathBuf>,
) -> Result<bool> {
    let aside = folder(out);
    let mut names = Names::default();
    let mut done = Vec::new();
    let mut kept = false;
    for rel in skipped {
        let from = aside.join(rel);
        if engine::link_on_the_way(out, &Path::new(FOLDER).join(rel)).is_some() {
            bail!("cannot return {} through a link", from.display());
        }
        match fs::symlink_metadata(&from) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("checking {}", from.display())),
            Ok(_) => {}
        }
        if engine::link_on_the_way(out, rel).is_some() {
            kept = true;
            continue;
        }
        let to = out.join(rel).with_file_name(names.on_disk(&from));
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        match platform::rename_no_replace(&from, &to) {
            Ok(()) => done.push(rel.as_path()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => kept = true,
            Err(e) => return Err(e).with_context(|| format!("returning {}", to.display())),
        }
    }
    if !done.is_empty() {
        flush(out, &done)?;
    }
    Ok(kept)
}

/// Whether the file at `rel` is still in the folder, waiting to go back.
pub(crate) fn set_aside_holds(out: &Path, rel: &Path) -> bool {
    fs::symlink_metadata(folder(out).join(rel)).is_ok()
}

/// Plain legacy Replace had no backup identities. Leave hard link endpoints
/// for inspection. Compare file IDs so a difference in
/// spelling on a case-insensitive volume cannot hide a protected backup.
pub(crate) fn remove_legacy_backups(out: &Path, links: &[crate::journal::Link]) -> Result<()> {
    let aside = folder(out);
    if !fs::symlink_metadata(&aside).is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    let endpoints = links
        .iter()
        .filter(|l| l.kind != crate::journal::LinkKind::Symbolic)
        .flat_map(|l| [&l.path, &l.target]);
    let mut protected = HashSet::new();
    for rel in endpoints {
        let path = aside.join(rel);
        match platform::path_identity(&path) {
            Ok(id) => {
                protected.insert((id.volume, id.file));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("checking {}", platform::shown_path(&path)));
            }
        }
    }
    let mut files = Vec::new();
    walk(&aside, &aside, &mut files)?;
    for rel in files {
        let path = aside.join(&rel);
        if engine::link_on_the_way(out, &rel).is_none()
            && fs::symlink_metadata(out.join(&rel)).is_ok_and(|m| !m.is_dir())
            && let Ok(id) = platform::path_identity(&path)
            && !protected.contains(&(id.volume, id.file))
        {
            fs::remove_file(&path)
                .with_context(|| format!("removing {}", platform::shown_path(&path)))?;
        }
    }
    Ok(())
}

/// A renamed backup or a file added between runs must survive cleanup.
pub(crate) fn remove_recorded(
    out: &Path,
    records: &std::collections::BTreeMap<PathBuf, platform::Identity>,
) -> Result<()> {
    let aside = folder(out);
    if !fs::symlink_metadata(&aside).is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    for (rel, record) in records {
        let path = aside.join(rel);
        // A rename changes ctime, but leaves the file number, size and mtime.
        if engine::link_on_the_way(&aside, rel).is_none()
            && let Ok(id) = platform::path_identity(&path)
            && (id.volume, id.file, id.size, id.mtime)
                == (record.volume, record.file, record.size, record.mtime)
        {
            fs::remove_file(&path)
                .with_context(|| format!("removing {}", platform::shown_path(&path)))?;
        }
    }
    Ok(())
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
        assert_eq!(free_name(&path).unwrap(), dir.path().join("report (2).pdf"));
        fs::write(dir.path().join("report (2).pdf"), b"").unwrap();
        fs::create_dir(dir.path().join("report (3).pdf")).unwrap();
        assert_eq!(free_name(&path).unwrap(), dir.path().join("report (4).pdf"));
    }

    #[test]
    fn free_name_without_an_extension_and_for_dotfiles() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            free_name(&dir.path().join("notes")).unwrap(),
            dir.path().join("notes (2)")
        );
        assert_eq!(
            free_name(&dir.path().join(".bashrc")).unwrap(),
            dir.path().join(".bashrc (2)")
        );
        assert_eq!(
            free_name(&dir.path().join("sub").join("a.b.c")).unwrap(),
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
                free_name(&dir.path().join(name)).unwrap(),
                dir.path().join(free),
                "{name}"
            );
        }
        fs::write(dir.path().join("backup (2).tar.gz"), b"").unwrap();
        assert_eq!(
            free_name(&dir.path().join("backup.tar.gz")).unwrap(),
            dir.path().join("backup (3).tar.gz")
        );
    }

    #[test]
    fn on_disk_gives_the_name_the_folder_has() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("B.TXT"), b"").unwrap();
        let exact = on_disk(dir.path(), Path::new("B.TXT"));
        assert_eq!(exact, dir.path().join("B.TXT"));
        // Where case is kept apart, `b.txt` is not there and keeps its name.
        let other = on_disk(dir.path(), Path::new("b.txt"));
        match dir.path().join("b.txt").exists() {
            true => assert_eq!(other, dir.path().join("B.TXT")),
            false => assert_eq!(other, dir.path().join("b.txt")),
        }
        assert_eq!(
            on_disk(dir.path(), Path::new("missing")),
            dir.path().join("missing")
        );
    }

    /// A name that folds like the entry's but is another file is not taken:
    /// the file set aside would be put back over it. Where case is kept
    /// apart `b.txt` is not `B.TXT`, and NTFS does not take `STRASSE` for
    /// `straße`; APFS folds both, so there every name is the one file.
    #[test]
    fn on_disk_takes_no_other_file_that_folds_alike() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("B.TXT"), b"").unwrap();
        fs::write(dir.path().join("stra\u{df}e"), b"").unwrap();
        for (asked, folds_to) in [("b.txt", "B.TXT"), ("STRASSE", "stra\u{df}e")] {
            let got = on_disk(dir.path(), Path::new(asked));
            let same = platform::path_identity(&dir.path().join(asked)).is_ok();
            let want = if same { folds_to } else { asked };
            assert_eq!(got, dir.path().join(want), "{asked}");
        }
    }

    /// A journal from before the names were kept left the file in the
    /// folder under the entry's name, and it goes back under that name.
    #[test]
    fn settle_puts_back_a_file_set_aside_under_the_entrys_name() {
        let out = tempfile::tempdir().unwrap();
        let out = out.path();
        fs::create_dir_all(folder(out).join("d")).unwrap();
        fs::create_dir_all(out.join("d")).unwrap();
        fs::write(folder(out).join("d/b.txt"), b"mine").unwrap();
        fs::write(out.join("d/b.txt"), b"extracted").unwrap();
        let r = Replace {
            merge: false,
            moved: true,
            keep: vec![],
            both: vec![PathBuf::from("d/b.txt")],
        };
        settle(
            out,
            &r,
            false,
            &Default::default(),
            &Default::default(),
            &Default::default(),
        )
        .unwrap();
        assert_eq!(fs::read(out.join("d/b.txt")).unwrap(), b"mine");
        assert_eq!(fs::read(out.join("d/b (2).txt")).unwrap(), b"extracted");
    }

    /// The name the archive's copy got is the one reported, past a
    /// `(2)` that is taken.
    #[test]
    fn settle_reports_where_each_copy_went() {
        let out = tempfile::tempdir().unwrap();
        let out = out.path();
        fs::create_dir_all(folder(out)).unwrap();
        fs::write(folder(out).join("b.txt"), b"mine").unwrap();
        fs::write(out.join("b.txt"), b"extracted").unwrap();
        fs::write(out.join("b (2).txt"), b"older").unwrap();
        let r = Replace {
            merge: false,
            moved: true,
            keep: vec![],
            both: vec![PathBuf::from("b.txt")],
        };
        let moved = settle(
            out,
            &r,
            false,
            &Default::default(),
            &Default::default(),
            &Default::default(),
        )
        .unwrap();
        assert_eq!(
            moved,
            vec![Beside {
                entry: PathBuf::from("b.txt"),
                beside: PathBuf::from("b (3).txt"),
            }]
        );
        assert_eq!(fs::read(out.join("b (3).txt")).unwrap(), b"extracted");
        // Run again after it finished, nothing is left to rename.
        assert_eq!(
            settle(
                out,
                &r,
                false,
                &Default::default(),
                &Default::default(),
                &Default::default()
            )
            .unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn a_swap_at_either_name_invalidates_a_byte_match() {
        for saved in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let a = dir.path().join("saved");
            let b = dir.path().join("extracted");
            fs::write(&a, b"same").unwrap();
            fs::write(&b, b"same").unwrap();
            let path = if saved { &a } else { &b };
            assert!(
                !compare_files(&a, &b, || {
                    fs::rename(path, dir.path().join("original")).unwrap();
                    fs::write(path, b"edit").unwrap();
                })
                .unwrap()
            );
            assert_eq!(fs::read(path).unwrap(), b"edit");
        }
    }

    #[test]
    fn merge_never_overwrites_a_late_arrival() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        fs::create_dir(folder(out)).unwrap();
        let saved = folder(out).join("photo.jpg");
        let entry = out.join("photo.jpg");
        fs::write(&saved, b"first").unwrap();
        fs::write(&entry, b"first").unwrap();
        let r = Replace {
            merge: true,
            moved: true,
            keep: vec![],
            both: vec![PathBuf::from("photo.jpg")],
        };
        let stages = [(PathBuf::from("photo.jpg"), [1; 16])]
            .into_iter()
            .collect();
        let result = settle_with(
            out,
            &r,
            false,
            &Default::default(),
            &stages,
            &Default::default(),
            |to| {
                if to.exists() {
                    fs::rename(to, out.join("previous.jpg")).unwrap();
                }
                fs::write(to, b"later").unwrap();
            },
        );
        assert_eq!(fs::read(&entry).unwrap(), b"later");
        assert!(result.is_err());
        assert_eq!(fs::read(&saved).unwrap(), b"first");
        assert_eq!(fs::read(out.join("photo (2).jpg")).unwrap(), b"first");
        let moved = settle(
            out,
            &r,
            false,
            &Default::default(),
            &stages,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(fs::read(&entry).unwrap(), b"first");
        assert_eq!(fs::read(out.join(&moved[0].beside)).unwrap(), b"later");
        remove_emptied(out).unwrap();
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
    fn a_merge_never_moves_a_file_missing_from_its_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = sample_zip(tmp.path());
        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();
        let job = engine::Job::open(&archive, false, None, Default::default()).unwrap();
        fs::write(out.join("top.txt"), b"new arrival").unwrap();
        let allowed = paths(&["sub/deep.bin"]);
        let error = set_aside(&job, &out, true, Some(&allowed)).unwrap_err();
        assert!(error.to_string().contains("top.txt"));
        assert_eq!(fs::read(out.join("top.txt")).unwrap(), b"new arrival");
        assert!(!folder(&out).join("top.txt").exists());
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

        set_aside(&job, &out, true, None).unwrap();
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
        set_aside(&job, &out, true, None).unwrap();
        assert_eq!(fs::read(aside.join("top.txt")).unwrap(), b"mine, top");

        assert_eq!(put_back(&out, None).unwrap(), 0);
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
        set_aside(&job, &out, true, None).unwrap();
        fs::write(out.join("top.txt"), b"extracted").unwrap();

        assert_eq!(put_back(&out, None).unwrap(), 1);
        assert_eq!(fs::read(out.join("top.txt")).unwrap(), b"extracted");
        assert_eq!(fs::read(folder(&out).join("top.txt")).unwrap(), b"mine");

        // Only over a file that is said to be the archive's copy.
        assert_eq!(put_back(&out, Some(&|_: &Path| false)).unwrap(), 1);
        assert_eq!(fs::read(out.join("top.txt")).unwrap(), b"extracted");
        assert_eq!(put_back(&out, Some(&|_: &Path| true)).unwrap(), 0);
        assert_eq!(fs::read(out.join("top.txt")).unwrap(), b"mine");
        assert!(fs::symlink_metadata(folder(&out)).is_err());
    }

    #[test]
    fn free_name_and_settle_stay_within_name_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("out");
        let aside = folder(&out);
        fs::create_dir_all(&aside).unwrap();

        let name = format!("{}.txt", "a".repeat(251));
        fs::write(out.join(&name), b"from-archive").unwrap();
        fs::write(aside.join(&name), b"original").unwrap();

        let cand = free_name(&out.join(&name)).unwrap();
        assert!(platform::name_len(cand.file_name().unwrap()) <= 255);

        let moved = settle(
            &out,
            &Replace {
                merge: false,
                moved: true,
                keep: vec![],
                both: vec![PathBuf::from(&name)],
            },
            false,
            &Default::default(),
            &Default::default(),
            &Default::default(),
        )
        .unwrap();
        assert_eq!(moved.len(), 1);
        assert_eq!(fs::read(out.join(&name)).unwrap(), b"original");
        assert_eq!(
            fs::read(out.join(&moved[0].beside)).unwrap(),
            b"from-archive"
        );
        assert!(platform::name_len(moved[0].beside.file_name().unwrap()) <= 255);

        let long_ext = format!("a.{}", "b".repeat(253));
        assert!(
            platform::name_len(
                free_name(&out.join(&long_ext))
                    .unwrap()
                    .file_name()
                    .unwrap()
            ) <= 255
        );
    }

    #[test]
    fn free_name_checks_existence_when_room_is_smaller_than_suffix_and_returns_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        fs::write(&path, b"orig").unwrap();
        fs::write(dir.path().join("a (2)"), b"existing").unwrap();

        let cand = free_name_with_limit(&path, 2, |_| false).unwrap();
        assert_eq!(cand, dir.path().join("a (3)"));

        // A non-NotFound lookup error (embedded NUL -> InvalidInput) must fail instead of spinning.
        assert!(free_name(&dir.path().join("bad\0name")).is_err());
    }
}
