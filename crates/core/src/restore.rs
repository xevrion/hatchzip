//! Turning a half-extracted archive back into a normal one.
//!
//! After an interrupted extraction the archive is a prefix of the original
//! that holds exactly the entries still to do, and its index lives in the
//! saved tail. Restore appends a new index for those entries, so any tool
//! opens the archive again. Nothing below `committed_len` moves, which is why
//! it needs no more free space than the new index takes.
//!
//! The order, and why each step is safe to interrupt:
//!
//! 1. Undo any earlier restore that was interrupted (see [`recover`]), and
//!    finish a pending truncation, so the archive is exactly what extraction
//!    left: `committed_len` bytes.
//! 2. Build the new index in memory. Anything restore refuses, it refuses
//!    here, before writing anything.
//! 3. Delete output files of batches that were never committed, as a resume
//!    does: those entries are still in the archive. A file at an entry's own
//!    path goes only while it holds the entry's bytes; anything else was
//!    put there after the run stopped and stays (see
//!    [`session::clear_for_restore`]). Make the links the journal holds for
//!    entries already cut off.
//! 4. Save the journal with `restoring` set to the bytes step 5 overwrites.
//!    From here on, any HatchZip run that finds the journal first cuts the
//!    archive back to `committed_len` and puts those bytes back.
//! 5. Overwrite what has to change below `committed_len` (only the 7z start
//!    header) and flush it. This comes before the append: a new index can be
//!    larger than the one extraction cut off, and once the archive is longer
//!    than it started, a write below its end is refused as a sign that
//!    another program changed it.
//! 6. Append the new index at `committed_len` and flush it. A native split
//!    ZIP whose `.zip` is gone gets a new `.zip` holding only the index
//!    instead, created where nothing is, as the disk after the last one
//!    left; undoing that is deleting it, as for any part past
//!    `committed_len`.
//! 7. Open the result as a fresh archive with the same parsers extraction
//!    uses, and check it lists exactly the entries left. If not, undo.
//! 8. If the extraction replaced files, move them back to the paths step 3
//!    cleared, where nothing extracted holds them.
//! 9. Remove the folders the run made (see [`Journal::made`]) that the
//!    entries left need and that are empty now. No other folder is touched.
//! 10. Delete the journal, then the saved tail. A journal without its tail
//!     can't be loaded, so the journal goes first; a tail left behind by a
//!     crash in between is never read again.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};

use crate::archive::names::NameMode;
use crate::archive::storage::Tail;
use crate::archive::{self, Kind};
use crate::engine::{self, Job};
use crate::fsutil;
use crate::journal::{DamagedEntry, Journal, Link, Paths};
use crate::renames::Renames;
use crate::{platform, replace, session};

pub struct Restored {
    pub link_warning: Option<String>,
    /// The first volume of the restored archive.
    pub archive: PathBuf,
    pub format: &'static str,
    /// Entries the restored archive holds: the ones not yet extracted.
    pub entries: usize,
    /// Where the extracted entries stay.
    pub output: PathBuf,
    /// The extraction kept the archive, so it was never changed and only
    /// the progress was discarded. The archive still holds every entry.
    pub kept: bool,
    /// No entry had been extracted yet, so the archive was never changed
    /// and nothing of it is in the output folder: the folders the run made
    /// for its entries were removed again.
    pub nothing_extracted: bool,
    /// Files the extraction replaced that stay in the replaced files folder
    /// (see [`crate::replace`]): the file extracted at their path is no
    /// longer in the archive, so it was not removed to make room.
    pub set_aside: usize,
    /// Copies extracted at the paths of files the person chose to keep,
    /// renamed so that those files could go back (see
    /// [`replace::put_back_chosen`]).
    pub beside: Vec<replace::Beside>,
    /// Entries the extraction saved as damaged before it was stopped (see
    /// [`session::skip_damaged`]). Their bytes were cut from the archive
    /// with the entries extracted whole, so they are not among the ones
    /// restored: what decoded of each stays in the output folder.
    pub damaged: Vec<DamagedEntry>,
    /// Where the list of them was left in the output folder
    /// ([`engine::DAMAGED_LIST`]), since the journal that recorded them is
    /// gone. `None` if there are none, or if it could not be written.
    pub damaged_list: Option<std::path::PathBuf>,
    /// Files at the paths of entries that restore would have removed, or
    /// put a replaced file back over, left as they are because they are not
    /// what the extraction wrote there: they changed after it stopped, or
    /// could not be compared with their entries. Relative to `output`.
    /// Whatever they replaced stays in the replaced files folder, counted
    /// in `set_aside`.
    pub changed: Vec<PathBuf>,
    /// Files restore would have removed, or put a replaced file back over,
    /// that it could not compare with their entries, so it left them as
    /// they are: an encrypted entry's, where the front end took no
    /// password, or a damaged one's. Relative to `output`.
    pub unchecked: Vec<PathBuf>,
}

/// What restore is given for a RAR with encrypted file names, which can
/// only be listed, and closed again, with the password.
#[derive(Clone, Copy)]
enum Password<'a> {
    /// The front end has no way to take one.
    NotTaken,
    /// The front end takes one, and this is what it was given. A missing
    /// one is refused with [`archive::PasswordNeeded`], so it can ask.
    Given(Option<&'a str>),
}

/// Restores the half-extracted archive `archive` names (any volume of a
/// split set works). `output`, if given, must be the folder the extraction
/// was started with (see [`session::check_output`]).
pub fn restore(archive: &Path, output: Option<&Path>) -> Result<Restored> {
    restore_named(archive, output, Password::NotTaken)
}

/// [`restore`] for a front end that takes a password. It is only used for
/// a RAR with encrypted file names: to read what is left, and to encrypt
/// the new end header as the archive's other headers are. A wrong one is
/// refused with [`archive::WrongPassword`] before anything is written, and
/// it is never stored.
pub fn restore_with_password(
    archive: &Path,
    output: Option<&Path>,
    password: Option<&str>,
) -> Result<Restored> {
    restore_named(archive, output, Password::Given(password))
}

fn restore_named(archive: &Path, output: Option<&Path>, password: Password) -> Result<Restored> {
    let (primary, paths) = session::locate(archive)?;
    if !paths.exists() {
        bail!(
            "{} is not partially extracted; there is nothing to restore",
            primary.display()
        );
    }
    let (journal, tail) = Journal::load(&paths)?;
    // Only the front end that started it knows the archive is its to delete;
    // anything else would put back a file that front end holds open.
    if journal.leave_archive && !session::deletes_archives() {
        bail!(
            "{} is being extracted by the app that started it, which deletes the archive \
             itself. Continue or finish the extraction in that app. Nothing was modified",
            primary.display()
        );
    }
    if journal.shared {
        bail!(
            "{} is being put back into {} by `hatchzip pack --restore`. Run `hatchzip pack \
             --restore {}` to complete it. Nothing was modified",
            primary.display(),
            journal.output.display(),
            primary.display()
        );
    }
    // `-o` is the only way to give a folder here, so one given is named.
    let given = output.map_or(session::Output::Default, |o| {
        session::Output::Named(o.to_path_buf())
    });
    session::check_output(&journal, &primary, &given)?;
    restore_loaded(journal, tail, &paths, primary, password)
}

/// Restore is refused because every entry is already extracted: there is
/// nothing to put back, and only finishing the extraction is left. Front
/// ends look for this error to say so in their own words.
#[derive(Debug)]
pub struct AllExtracted(&'static str);

impl std::fmt::Display for AllExtracted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for AllExtracted {}

/// Restore is refused because a split archive handed over open can't be
/// rebuilt on that device: parts emptied during the run are deleted by the
/// caller, and a split ZIP's index would need a new file there. Front ends
/// look for this error to say so in their own words without offering to drop
/// the run.
#[derive(Debug)]
pub struct SplitCannotRestore(String);

impl std::fmt::Display for SplitCannotRestore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SplitCannotRestore {}

/// [`restore`] for an archive handed over open as `file`, called `name`,
/// whose progress files are `paths` ([`Paths::held`]). Refused, with
/// nothing changed, unless `file` is the one the extraction began on (see
/// [`session::open_held`]). An extraction that kept the archive only loses
/// its progress; the caller deletes nothing either way.
pub fn restore_held(file: &fs::File, name: &Path, paths: &Paths) -> Result<Restored> {
    restore_held_named(file, name, paths, Password::NotTaken)
}

/// [`restore_held`] for a front end that takes a password, as
/// [`restore_with_password`]: restore asks for one with
/// [`archive::PasswordNeeded`] when it needs it to check a file an
/// encrypted entry was extracted to, and refuses a wrong one, before
/// anything is touched.
pub fn restore_held_with_password(
    file: &fs::File,
    name: &Path,
    paths: &Paths,
    password: Option<&str>,
) -> Result<Restored> {
    restore_held_named(file, name, paths, Password::Given(password))
}

fn restore_held_named(
    file: &fs::File,
    name: &Path,
    paths: &Paths,
    password: Password,
) -> Result<Restored> {
    if !paths.exists() {
        bail!(
            "{} is not partially extracted; there is nothing to restore",
            name.display()
        );
    }
    let run = paths.lock_run()?;
    // A split set handed over open is not rebuilt: the parts the run
    // emptied are deleted by whoever handed them over, and a split ZIP's
    // index would need a new file there.
    if Journal::load(paths).is_ok_and(|(j, _)| j.parts.len() > 1) {
        return Err(SplitCannotRestore(format!(
            "{} is a split archive that can't be given back what is left of it on this device. \
             Continue the extraction instead. Nothing was modified",
            name.display()
        ))
        .into());
    }
    let (journal, tail) = session::load_held(file, Vec::new(), name, paths, Some(run))?;
    restore_loaded(journal, tail, paths, name.to_path_buf(), password)
}

/// Whether [`restore`] could give back the archive of this extraction, for a
/// front end deciding whether to suggest it. Reads only: the same journal
/// checks `restore` makes before it touches anything. An extraction that kept
/// the archive can always be stopped, since restoring only drops progress.
pub fn can_restore(journal: &Journal) -> bool {
    journal.keep || (!journal.done && journal.resume.is_none() && journal.archive_present())
}

fn restore_loaded(
    mut journal: Journal,
    tail: Arc<Tail>,
    paths: &Paths,
    primary: PathBuf,
    password: Password,
) -> Result<Restored> {
    session::check_recorded_case(&journal)?;
    // The refusals below are the ones `can_restore` predicts; keep the two
    // in step.
    if journal.keep {
        return discard(&mut journal, tail, paths, password);
    }
    // The final commit was journaled: every entry is extracted and the
    // archive only waits to be removed. Truncating it back would leave a
    // file that is no longer the original and no longer an archive.
    if journal.done {
        engine::check_pending_replacements(&journal, paths)?;
        if !journal.links.is_empty() {
            return Err(AllExtracted(
                "every entry is already extracted, so there is nothing to restore; only the \
                 links remain to be created. Run extract to create them",
            )
            .into());
        }
        return Err(AllExtracted(
            "every entry is already extracted; run extract to complete the cleanup",
        )
        .into());
    }
    if !journal.archive_present() {
        session::check_first_part_gone(&journal)?;
        return Err(AllExtracted(
            "all entries are already extracted. Run extract to complete the cleanup",
        )
        .into());
    }
    // A streamed entry gives its archive bytes back while it is extracted,
    // and the journal holds a resume point exactly as long as some are gone.
    // An entry with holes in it can't go back into an archive.
    if let Some(r) = &journal.resume {
        if r.stream.is_some() {
            let unit = if journal.rar_point().is_some() {
                "a solid RAR archive"
            } else {
                "a compressed tar or a 7z solid block"
            };
            bail!(
                "{} cannot be restored: part of its compressed data may already be released, \
                 and {unit} cannot be rebuilt from what remains. \
                 Run extract to complete the extraction instead",
                primary.display()
            );
        }
        bail!(
            "{} cannot be restored: a large entry was being extracted, and the archive space \
             of its first {} may already be released. Run extract to complete the \
             extraction instead",
            primary.display(),
            engine::human(r.written)
        );
    }
    recover(&mut journal, paths)?;
    let given = password_for(&journal, password);
    let job = open_left(&journal, tail.clone(), password, &primary, "restored")?;
    job.refresh_rar_ids(&mut journal);
    // Asked for, and proven, before anything is written.
    let named = session::named_uncommitted(&job, &journal.output, false);
    let decrypting = with_password(&journal, tail.clone(), password, &job, &named)?;
    if job.units.is_empty() {
        if !journal.links.is_empty() {
            return Err(AllExtracted(
                "every entry is already extracted, so there is nothing to restore; only the \
                 links remain to be created. Run extract to create them",
            )
            .into());
        }
        return Err(AllExtracted(
            "all entries are already extracted. Run extract to complete the extraction",
        )
        .into());
    }
    let out = journal.output.clone();
    let keep = journal.committed_len;

    let remaining: HashMap<&Path, &archive::Item> = job
        .units
        .iter()
        .flat_map(|u| &u.items)
        .map(|i| (i.path.as_path(), i))
        .collect();
    // Links are made at the very end of an extraction, so the journal holds
    // every link whose entry is already cut off. A tar hard link whose
    // target is still in the archive can't be made yet; it goes back in.
    let mut links = engine::as_made(&journal.links);
    let skipped = engine::skip_damaged_targets(&mut links, &journal.damaged);
    let (back_in, make): (Vec<&Link>, Vec<&Link>) = links.iter().partition(|l| {
        l.kind != crate::journal::LinkKind::Symbolic && remaining.contains_key(l.target.as_path())
    });
    if job.format_name == archive::RAR && !back_in.is_empty() {
        bail!(
            "a RAR file reference still needs a file in the archive. Resume extraction before restoring the archive"
        );
    }
    let mut expected: Vec<(PathBuf, Kind, u64)> = job
        .units
        .iter()
        .flat_map(|u| &u.items)
        .map(|i| (i.path.clone(), i.kind.clone(), i.size))
        .collect();
    expected.extend(back_in.iter().map(|l| {
        // As `size_links` gives it: a link to a symbolic link has none.
        let target = remaining[l.target.as_path()];
        let size = if target.kind == Kind::File {
            target.size
        } else {
            0
        };
        (l.path.clone(), Kind::HardLink(l.target.clone()), size)
    }));
    expected.sort_by(|a, b| a.0.cmp(&b.0));

    // Nothing was cut off yet, so the archive is still the original, index
    // and all.
    let untouched = keep == job.storage.original_len();
    let index = if untouched {
        None
    } else {
        // The links go back under the archive's names, not the ones they
        // were given on the way out.
        let original = |p: &Path| job.renamed.original(p);
        let hard: Vec<(PathBuf, PathBuf)> = back_in
            .iter()
            .map(|l| (original(&l.path), original(&l.target)))
            .collect();
        let hard: Vec<(&Path, &Path)> = hard
            .iter()
            .map(|(p, t)| (p.as_path(), t.as_path()))
            .collect();
        Some(archive::rebuild_index(
            job.format_name,
            &job.storage,
            tail,
            keep,
            &hard,
            given,
            journal.fixed_zip64,
        )?)
    };

    // A split ZIP whose `.zip` the extraction deleted gets a new one holding
    // only the index. Whatever is at that name now is someone else's.
    let new_last = index
        .as_ref()
        .filter(|i| i.new_last)
        .and_then(|_| job.storage.parts().last())
        .map(|p| p.path.clone());
    if let Some(last) = &new_last
        && fs::symlink_metadata(last).is_ok()
    {
        bail!(
            "{} exists, and restore writes the archive's new index there. Move it away and run \
             restore again. The archive was not modified",
            last.display()
        );
    }

    let not_ours =
        session::clear_for_restore(&job, decrypting.as_ref().unwrap_or(&job), &out, false)?;
    drop(decrypting);
    let make: Vec<Link> = make.into_iter().cloned().collect();
    let made = engine::make_recorded_links(&make, &mut journal, paths, &out);
    let report = made.map_err(|e| {
        anyhow::anyhow!(
            "{e:#}\nRestore stopped before writing a new index. Resolve the problem shown for \
             each link, then run restore again"
        )
    })?;

    if let Some(index) = index {
        let mut undo = Vec::with_capacity(index.patches.len());
        for (at, bytes) in &index.patches {
            let mut old = vec![0; bytes.len()];
            let mut r = job.storage.reader(None);
            r.seek(SeekFrom::Start(*at))?;
            r.read_exact(&mut old)
                .with_context(|| format!("reading {}", primary.display()))?;
            undo.push((*at, old));
        }
        // From here on what lies above the cut of a held archive is the
        // index about to be appended, recorded before the journal says a
        // restore is under way, so a file handed over meanwhile is still
        // checked there.
        if let Some(held) = journal.held.as_mut() {
            held.identity.note_append(keep, &index.append);
            held.identity.save(paths)?;
        }
        if let Some(id) = &mut journal.merge_input {
            id.note_append(keep, &index.append);
        }
        job.storage.note_overwritten(&undo);
        journal.restoring = Some(undo);
        journal.save(paths)?;

        // Patched before the append, which can leave the archive longer than write_at allows.
        for (at, bytes) in &index.patches {
            job.storage
                .write_at(*at, bytes)
                .context("writing the new index")?;
        }
        let written = match &new_last {
            Some(last) => match write_new_part(last, &index.append) {
                // Another program put a file there after the check above.
                // Nothing was written, and undoing a restore cuts that name
                // away, so the restore is called off before anything else.
                Err(e)
                    if e.chain().any(|c| {
                        c.downcast_ref::<io::Error>()
                            .is_some_and(|io| io.kind() == io::ErrorKind::AlreadyExists)
                    }) =>
                {
                    journal.restoring = None;
                    journal.save(paths)?;
                    bail!(
                        "{} appeared while restore was starting, and restore writes the \
                         archive's new index there. Move it away and run restore again. The \
                         archive was not modified",
                        last.display()
                    );
                }
                r => r,
            },
            None => job.storage.write_at(keep, &index.append),
        };
        written.context("writing the new index")?;
        engine::crash_point("restore-appended");
        engine::crash_point("restore-written");

        let names = journal.name_mode();
        let found = match &journal.held {
            Some(held) => reopen_held(&held.file, &primary, given, names, &job.renamed),
            None => reopen(&primary, &job, keep, new_last.as_deref(), given, names),
        };
        if !matches!(&found, Ok(f) if *f == expected) {
            drop(job);
            recover(&mut journal, paths)?;
            let why = match found {
                Ok(_) => "it does not list the same entries as the remaining archive".to_string(),
                Err(e) => format!("{e:#}"),
            };
            bail!(
                "the restored archive failed verification ({why}) and the restore was reverted. \
                 No data was lost. Run extract to complete the extraction, and report this issue"
            );
        }
    }
    let format = job.format_name;
    let left = left_in(&job);
    let folders = crate::folders::needed(&job.units);
    drop(job);
    // Files extracted in place are the only copy of their entries now, so
    // a replaced file whose path one of them holds stays aside, unless the
    // person chose to keep it: then that file is moved beside it.
    let (set_aside, beside) = put_back(&mut journal, paths, None, &left)?;
    remove_empty_folders(&folders, &journal);
    engine::crash_point("restore-folders-removed");
    let damaged_list = engine::leave_damaged_list(&journal, &out);

    remove(&paths.journal)?;
    fsutil::sync_dir(paths.journal.parent().unwrap_or(Path::new(".")))?;
    remove(&paths.tail)?;
    remove(&paths.folders)?;
    for state in &paths.state {
        remove(state)?;
    }
    if let Some(identity) = &paths.identity {
        remove(identity)?;
    }
    paths.remove_stub()?;
    // Left behind, the record would vouch for whatever journal next turns up
    // next to an archive at this path. A held run never wrote one, and its
    // name may be another archive's path.
    if paths.beside_archive() {
        crate::chosen::forget(&paths.archive);
    }
    Ok(Restored {
        link_warning: report.warning(skipped),
        archive: primary,
        format,
        entries: expected.len(),
        output: out,
        kept: false,
        nothing_extracted: untouched,
        set_aside,
        beside,
        damaged: journal.damaged,
        damaged_list,
        changed: not_ours.changed,
        unchecked: not_ours.unchecked,
    })
}

/// An extraction that keeps the archive never changed it, so there is
/// nothing to rebuild: uncommitted output, including the open streamed file,
/// is deleted, and the progress files go. Committed files stay, except
/// where they replaced a file: the archive still holds them, so the
/// replaced file goes back over one that still holds its entry's bytes.
/// One changed since stays, with the replaced file left aside.
fn discard(
    journal: &mut Journal,
    tail: Arc<Tail>,
    paths: &Paths,
    password: Password,
) -> Result<Restored> {
    let primary = journal.active_parts()[0].0.clone();
    let mut restored = Restored {
        link_warning: None,
        archive: primary.clone(),
        format: "",
        entries: 0,
        output: journal.output.clone(),
        kept: true,
        nothing_extracted: false,
        set_aside: 0,
        beside: Vec::new(),
        damaged: journal.damaged.clone(),
        damaged_list: None,
        changed: Vec::new(),
        unchecked: Vec::new(),
    };
    // Moved away by the person: nothing says which files are half written,
    // and nothing else is left to do.
    let present = journal.archive_present();
    let mut ours = Vec::new();
    let mut folders = Vec::new();
    if present {
        let out = journal.output.clone();
        let job = open_left(journal, tail.clone(), password, &primary, "discarded")?;
        // The archive was never cut, so every entry, a half streamed one
        // included, is compared from its start.
        let given = password_for(journal, password);
        // Should it not open, nothing committed is compared, so no replaced
        // file goes back over one, and discarding the progress goes on.
        let mut whole = Job::reopen_kept_whole(journal, tail.clone(), given).ok();
        let named = session::named_uncommitted(&job, &out, true);
        let (replaced, occupied) = match (&whole, &journal.replace) {
            (_, None) => (Vec::new(), Vec::new()),
            (Some(w), Some(_)) => (replaced_at_committed(&out, w, &named), Vec::new()),
            (None, Some(_)) => {
                let mut taken = replace::occupied(&out)?;
                taken.retain(|rel| !named.contains(rel));
                (Vec::new(), taken)
            }
        };
        if let Some(w) = whole.take() {
            let all: Vec<PathBuf> = named.iter().chain(&replaced).cloned().collect();
            // Asked for, and proven, before anything is removed.
            whole = Some(with_password(journal, tail, password, &w, &all)?.unwrap_or(w));
        }
        let compare = whole.as_ref().unwrap_or(&job);
        let left = session::clear_for_restore(&job, compare, &out, true)?;
        restored.format = job.format_name;
        restored.entries = job.item_count();
        // Committed files are flushed, so a power cut left nothing short of
        // them: only the entry's very bytes may be written over.
        let (mut same, unchecked) = session::same_as_entries(compare, &out, &replaced, false);
        if job.merging {
            same.retain(|rel, id| {
                journal
                    .owned
                    .get(rel)
                    .is_some_and(|record| record.check(&out.join(rel), id).is_ok())
            });
        }
        restored.changed = left.changed;
        restored.unchecked = left.unchecked;
        restored.unchecked.extend(occupied);
        for rel in replaced {
            if unchecked.contains(&rel) {
                restored.unchecked.push(rel);
            } else if !same.contains_key(&rel) {
                restored.changed.push(rel);
            }
        }
        restored.changed.sort();
        restored.unchecked.sort();
        ours = same.into_values().collect();
        restored.nothing_extracted = journal.committed_len == job.storage.original_len();
        folders = crate::folders::needed(&job.units);
    }
    // Without the archive, an extracted file may be the last copy, and
    // nothing is left to extract.
    let over = |to: &Path| crate::platform::path_identity(to).is_ok_and(|id| ours.contains(&id));
    let over: Option<&dyn Fn(&Path) -> bool> = present.then_some(&over);
    (restored.set_aside, restored.beside) = put_back(journal, paths, over, &HashSet::new())?;
    remove_empty_folders(&folders, journal);
    restored.damaged_list = engine::leave_damaged_list(journal, &journal.output);
    paths.remove()?;
    Ok(restored)
}

/// See [`session::discard_held`], which holds the run folder's lock. Files
/// the extraction replaced go back where they were, as far as no file
/// extracted holds their paths, and the list of damaged entries is left in
/// the output folder, since the journal that recorded them goes. Only a
/// journal that is not there has nothing to put back; one that can't be
/// read stops the discard, which would otherwise lose what it records.
pub(crate) fn discard_held(paths: &Paths) -> Result<session::Discarded> {
    let mut discarded = session::Discarded::default();
    if paths.exists() {
        let (mut journal, _) = Journal::load(paths)?;
        (discarded.set_aside, discarded.beside) =
            put_back(&mut journal, paths, None, &HashSet::new())?;
        discarded.damaged_list = engine::leave_damaged_list(&journal, &journal.output);
    }
    paths.remove()?;
    Ok(discarded)
}

/// Moves the files the extraction replaced back where they were (see
/// [`replace::put_back`]) and returns how many stay aside. The journal
/// first says the move aside is undone, so if this is interrupted, no run
/// deletes a file at the path of an entry left to do as its own: a restore
/// carries on putting files back, and an extraction moves them aside again.
///
/// With `over`, a file goes back over what is at its path where `over`
/// says that is the archive's copy (see [`replace::put_back`]). Without,
/// what was extracted stays, and a file the person chose to
/// keep goes back under its own name with that copy moved beside it (see
/// [`replace::put_back_chosen`]), to no name of an entry in `left`, which
/// holds them by [`fold`]. Returns how many stay, and where each copy went.
fn put_back(
    journal: &mut Journal,
    paths: &Paths,
    over: Option<&dyn Fn(&Path) -> bool>,
    left: &HashSet<String>,
) -> Result<(usize, Vec<replace::Beside>)> {
    let Some(r) = journal.replace.as_mut() else {
        return Ok((0, Vec::new()));
    };
    if r.merge && r.both.is_empty() {
        // The journal records the merge policy, but no folder was created.
        return Ok((0, Vec::new()));
    }
    r.moved = false;
    journal.save(paths)?;
    let r = journal
        .replace
        .as_ref()
        .unwrap()
        .without_skipped(&journal.skipped_references);
    let beside = match over {
        Some(_) => Vec::new(),
        None => replace::put_back_chosen(&journal.output, &r, &|p| left.contains(&fold(p)))?,
    };
    Ok((replace::put_back(&journal.output, over)?, beside))
}

/// For a kept archive whose extraction replaced files: the files it
/// committed at the paths of files it set aside, which restore compares
/// with their entries before it puts a replaced file back over one. `job`
/// is the archive with every entry ([`Job::reopen_kept_whole`]); `named`
/// are uncommitted files, compared on their own.
fn replaced_at_committed(out: &Path, job: &Job, named: &[PathBuf]) -> Vec<PathBuf> {
    let aside = replace::folder(out);
    job.units
        .iter()
        .flat_map(|u| &u.items)
        .filter(|i| i.kind == Kind::File && !named.contains(&i.path))
        .filter(|i| fs::symlink_metadata(aside.join(&i.path)).is_ok())
        .filter(|i| fs::symlink_metadata(out.join(&i.path)).is_ok_and(|m| m.is_file()))
        .map(|i| i.path.clone())
        .collect()
}

/// The archive opened again with the password, to compare files at `rels`
/// with their entries, where some of those are encrypted. Restore itself
/// only needs a RAR's password, for its names, but comparing needs any
/// format's to decrypt the data. A front end that takes a password and
/// gave none is asked for it ([`archive::PasswordNeeded`]), and a wrong one
/// is refused ([`archive::WrongPassword`]), before anything is touched. One
/// that takes none compares without it, and those files are left as they
/// are, unchecked. `None` when `job` itself does.
fn with_password(
    journal: &Journal,
    tail: Arc<Tail>,
    password: Password,
    job: &Job,
    rels: &[PathBuf],
) -> Result<Option<Job>> {
    let encrypted = job
        .units
        .iter()
        .filter(|u| u.encrypted)
        .flat_map(|u| &u.items)
        .any(|i| rels.contains(&i.path));
    let p = match password {
        _ if !encrypted => return Ok(None),
        Password::NotTaken => return Ok(None),
        Password::Given(None) => return Err(archive::PasswordNeeded.into()),
        Password::Given(Some(p)) => p,
    };
    let job = match journal.keep {
        true => Job::reopen_kept_whole(journal, tail, Some(p))?,
        false => Job::resume(journal, tail, false, Some(p), Default::default())?,
    };
    job.check_password()?;
    Ok(Some(job))
}

/// `rel` as [`put_back`] compares it with the entries left, which a volume
/// that ignores case would find by a name spelt otherwise.
fn fold(rel: &Path) -> String {
    fsutil::fold_name(&platform::forward_slashes(rel))
}

/// Removes the folders the run made (see [`Journal::made`]) that the
/// entries still in the archive need, deepest first, where they are empty
/// now that the files a batch wrote without committing are gone, then the
/// output folder itself if the run made it and it is empty. A folder that
/// was there before the run stays, empty or not, and so does one holding
/// anything and a link, whatever it points to. Failing to remove one is
/// not worth failing a restore that already succeeded.
fn remove_empty_folders(needed: &[PathBuf], journal: &Journal) {
    let out = &journal.output;
    let made = needed
        .iter()
        .filter(|d| crate::folders::is_made(d, &journal.made))
        .map(|d| out.join(d));
    let whole = journal.made.iter().any(|m| m.as_os_str().is_empty());
    for dir in made.chain(whole.then(|| out.clone())) {
        if fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            let _ = fs::remove_dir(&dir);
        }
    }
}

/// The paths of the entries `job` still holds, for [`put_back`].
fn left_in(job: &Job) -> HashSet<String> {
    job.units
        .iter()
        .flat_map(|u| &u.items)
        .map(|i| fold(&i.path))
        .collect()
}

/// Whether restore can use a password to read encrypted file names: always
/// for RAR (whose new end header can be encrypted), and for any kept
/// extraction (discarding progress never writes to the archive).
fn can_decrypt_names(journal: &Journal) -> bool {
    journal.format == archive::RAR || journal.keep
}

/// The password restore uses to open the archive. Restoring rewrites the
/// index only and never decrypts file data, so it needs none, except where
/// the file names are encrypted too. A RAR's new end header can be
/// encrypted like the rest of its headers, and a kept extraction never
/// writes to the archive; an in-place 7z with an encrypted header would
/// get a new header that is not, so it is refused even with the password.
fn password_for<'a>(journal: &Journal, password: Password<'a>) -> Option<&'a str> {
    match password {
        Password::Given(p) if can_decrypt_names(journal) => p,
        _ => None,
    }
}

/// What is left of the archive, opened as a resume does it.
fn open_left(
    journal: &Journal,
    tail: Arc<Tail>,
    password: Password,
    primary: &Path,
    what: &str,
) -> Result<Job> {
    let given = password_for(journal, password);
    Job::resume(journal, tail, true, given, Default::default()).map_err(|e| {
        if !e.is::<archive::PasswordNeeded>() {
            e
        } else if matches!(password, Password::Given(_)) && can_decrypt_names(journal) {
            e.context(format!(
                "{} has encrypted file names, so it can only be {what} with the password",
                primary.display()
            ))
        } else {
            names_encrypted(primary, what, can_decrypt_names(journal))
        }
    })
}

/// An archive that can't be read without a password the front end has no
/// way to take, or a 7z whose new header restore could not encrypt, is
/// refused with what to do instead.
fn names_encrypted(primary: &Path, what: &str, can_decrypt: bool) -> anyhow::Error {
    let why = if can_decrypt {
        "that needs the password, which restore does not take here"
    } else {
        "restore cannot write an encrypted header for a 7z archive"
    };
    anyhow::anyhow!(
        "{} has encrypted file names, so this extraction cannot be {what}: {why}. Run extract \
         with the password to complete the extraction instead",
        primary.display()
    )
}

/// Opens the archive as a fresh one, the way a later extraction would, and
/// lists what is in it, under the names the extraction gave its entries.
fn reopen(
    primary: &Path,
    original: &Job,
    keep: u64,
    new_last: Option<&Path>,
    password: Option<&str>,
    names: NameMode,
) -> Result<Vec<(PathBuf, Kind, u64)>> {
    let job = if original.storage.selected_volumes() {
        original.reopen_volume_prefix(keep, new_last, password, names)?
    } else {
        Job::open_as_is(
            primary,
            false,
            password,
            names,
            Default::default(),
            &original.renamed,
        )?
    };
    let mut found: Vec<_> = job
        .units
        .iter()
        .flat_map(|u| &u.items)
        .map(|i| (i.path.clone(), i.kind.clone(), i.size))
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

/// [`reopen`] for an archive handed over open, which is one file.
fn reopen_held(
    file: &fs::File,
    name: &Path,
    password: Option<&str>,
    names: NameMode,
    renamed: &Renames,
) -> Result<Vec<(PathBuf, Kind, u64)>> {
    let job = Job::open_held_as_is(file, name, password, names, renamed)?;
    let mut found: Vec<_> = job
        .units
        .iter()
        .flat_map(|u| &u.items)
        .map(|i| (i.path.clone(), i.kind.clone(), i.size))
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

/// Puts an archive whose restore was interrupted back the way extraction
/// left it: cuts off whatever restore appended past `committed_len` and puts
/// back the bytes it overwrote below. Every run that opens a half-extracted
/// archive for writing does this first, so `extract` continues and `restore`
/// starts over.
pub(crate) fn recover(journal: &mut Journal, paths: &Paths) -> Result<()> {
    if journal.restoring.is_none() {
        return Ok(());
    }
    // Opened while the journal still says a restore was under way, which
    // the check of a held archive needs: the restore wrote over some of
    // the bytes it compares and appended past the cut.
    let mut storage = journal.reopen_storage(true)?;
    let undo = journal.restoring.take().unwrap_or_default();
    if let Some(ids) = journal.volume_bindings()? {
        storage = storage.with_volume_bindings(ids);
        storage.note_overwritten(&undo);
    }
    storage
        .cut_to(journal.committed_len)
        .context("undoing an interrupted restore")?;
    for (at, bytes) in &undo {
        storage
            .write_at(*at, bytes)
            .context("undoing an interrupted restore")?;
    }
    drop(storage);
    journal.save(paths)
}

/// Creates the new last segment of a split ZIP at `path`, never over
/// anything already there, and flushes it and its folder. Undoing it is
/// deleting it, which [`recover`] does with every recorded part past
/// `committed_len`.
fn write_new_part(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = crate::platform::create_new_no_follow(path)
        .with_context(|| format!("creating {}", path.display()))?;
    io::Write::write_all(&mut f, bytes).with_context(|| format!("writing {}", path.display()))?;
    f.sync_all()
        .with_context(|| format!("flushing {}", path.display()))?;
    drop(f);
    fsutil::sync_dir(path.parent().unwrap_or(Path::new(".")))
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_held_refuses_split_archive_with_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let first = d.join("game.7z.001");
        fs::write(&first, b"part1").unwrap();
        let run_dir = d.join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let paths = Paths::held(Path::new("game.7z.001"), &run_dir);
        let tail = b"saved tail";
        let doc = serde_json::json!({
            "version": 3,
            "format": "7z",
            "parts": [["game.7z.001", 10], ["game.7z.002", 10]],
            "tail_start": 10,
            "tail_crc": crc32fast::hash(tail),
            "output": d.join("out"),
            "total_size": 0,
            "committed_len": 10,
            "links": [],
        });
        fs::write(&paths.journal, doc.to_string()).unwrap();
        fs::write(&paths.tail, tail).unwrap();

        let file = fs::File::open(&first).unwrap();
        let err = restore_held(&file, Path::new("game.7z.001"), &paths)
            .err()
            .expect("held split archive restore must be refused");
        assert!(
            err.downcast_ref::<SplitCannotRestore>().is_some(),
            "expected SplitCannotRestore, got {err:#}"
        );
        assert!(
            format!("{err:#}").contains("is a split archive that can't be given back"),
            "{err:#}"
        );
        assert!(paths.journal.exists());
    }
}
