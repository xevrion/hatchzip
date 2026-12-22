//! Packing a folder into a ZIP or 7z archive, as the main window does it: the plan both
//! ways, the run and putting the files back. Everything here runs on a
//! worker thread and returns plain values; the window words them.
//!
//! Removing files is the engine's job alone (`pack::remove::run`), under its
//! rule that no file goes before its bytes are in the archive, flushed,
//! compared with the file and journaled. Nothing here removes anything.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use hatchzip_core::archive::WrongPassword;
use hatchzip_core::human;
use hatchzip_core::pack::remove::{self, FolderId};
use hatchzip_core::pack::{self, Format, Method, Password, Stopped};

use crate::PlanView;

/// The command line's default, `pack` without `--store` or `--level`.
pub const METHOD: Method = Method::Deflate(6);

/// What a folder needs, both ways, worked out before anything is written.
pub struct Planned {
    pub archive: PathBuf,
    pub files: u64,
    pub bytes: u64,
    pub free: u64,
    pub keep_free: u64,
    /// The most an archive of the whole folder takes, or why the folder
    /// can't be packed and kept.
    pub keep: Result<u64, String>,
    /// What a pack that removes the files needs free, or why it is refused.
    pub remove: Result<u64, String>,
    /// An interrupted pack of this folder that removes its files: only
    /// going on with it, or putting the files back, is offered.
    pub resuming: bool,
    /// Putting the files back from an interrupted pack of this folder was
    /// started and stopped: only finishing that is offered.
    pub restoring: bool,
    /// Which folder was planned. A run goes ahead only in the same one, so
    /// the name typed into the prompt is for the folder that was shown.
    pub folder: FolderId,
}

impl Planned {
    pub fn keep_fits(&self) -> bool {
        self.keep
            .as_ref()
            .is_ok_and(|n| n.saturating_add(self.keep_free) <= self.free)
    }

    pub fn remove_fits(&self) -> bool {
        self.remove
            .as_ref()
            .is_ok_and(|n| n.saturating_add(self.keep_free) <= self.free)
    }

    /// The verdict the space panel shows for one way.
    pub fn view(&self, way: &Result<u64, String>) -> PlanView {
        let mut view = PlanView {
            ready: true,
            free: human(self.free).into(),
            keep: human(self.keep_free).into(),
            ..Default::default()
        };
        match way {
            Ok(needed) => {
                let used = needed.saturating_add(self.keep_free);
                view.needed = human(*needed).into();
                view.fits = used <= self.free;
                if !view.fits {
                    view.short = human(used - self.free).into();
                }
                view.meter = if self.free == 0 {
                    1.0
                } else {
                    (used as f64 / self.free as f64).min(1.0) as f32
                };
            }
            Err(why) => {
                view.refusal = why.as_str().into();
                view.meter = 1.0;
            }
        }
        view
    }
}

/// `Photos` packs into `Photos.zip` next to it, as on the command line.
pub fn default_archive(folder: &Path) -> PathBuf {
    let folder = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    let mut name = folder.file_name().unwrap_or_default().to_os_string();
    name.push(".zip");
    folder.with_file_name(name)
}

fn options(keep_free: u64, encrypt: bool) -> remove::Options {
    remove::Options {
        method: METHOD,
        encrypt,
        keep_free,
        keep_hard_links: false,
        drop_metadata: false,
        allow_sparse: false,
    }
}

fn why(e: anyhow::Error) -> String {
    crate::work::sentence(&format!("{e:#}"))
}

/// Plans `folder` both ways into `chosen`, or into the archive an
/// interrupted pack of it was going into, or into the default name.
pub fn plan(folder: &Path, chosen: Option<&Path>, keep_free: u64, seven: bool) -> Result<Planned> {
    let canonical = std::fs::canonicalize(folder)
        .with_context(|| format!("cannot open the folder {}", folder.display()))?;
    let id = FolderId::of(&canonical)?;
    // Source removal, continuation and restoration are ZIP-only. Never
    // inspect a removal journal as a possible action on a 7z destination.
    if seven {
        let archive = chosen
            .map(Path::to_owned)
            .unwrap_or_else(|| default_archive(folder).with_extension("7z"));
        let plan = pack::plan(folder, &archive, Format::SevenZ, false)?;
        return Ok(Planned {
            archive: plan.archive,
            files: plan.files,
            bytes: plan.bytes,
            free: plan.available,
            keep_free,
            keep: Ok(plan.needed),
            remove: Err(String::new()),
            resuming: false,
            restoring: false,
            folder: id,
        });
    }
    let archive = match chosen {
        Some(a) => a.to_path_buf(),
        None => remove::interrupted(folder).unwrap_or_else(|| default_archive(folder)),
    };
    if remove::restoring(&archive) && remove::packs_from(&archive, folder) {
        return Ok(Planned {
            archive,
            files: 0,
            bytes: 0,
            free: 0,
            keep_free,
            keep: Err(String::new()),
            remove: Err(String::new()),
            resuming: false,
            restoring: true,
            folder: id,
        });
    }
    // Planned without encryption, which adds 50 bytes or so a file: the
    // run plans again with it.
    let removing = remove::plan(folder, &archive, &options(keep_free, false));
    if let Ok(p) = &removing
        && p.resuming()
    {
        return Ok(Planned {
            archive: p.archive.clone(),
            files: p.files,
            bytes: p.bytes,
            free: p.available,
            keep_free,
            keep: Err(String::new()),
            remove: Ok(p.needed),
            resuming: true,
            restoring: false,
            folder: p.source_id,
        });
    }
    let keeping = pack::plan(folder, &archive, METHOD, false);
    let (files, bytes, free, archive) = match (&keeping, &removing) {
        (Ok(p), _) => (p.files, p.bytes, p.available, p.archive.clone()),
        (Err(_), Ok(p)) => (p.files, p.bytes, p.available, p.archive.clone()),
        // Refused both ways: the folder itself is the problem, and the plain
        // pack says why most simply.
        (Err(_), Err(_)) => return keeping.map(|_| unreachable!()),
    };
    Ok(Planned {
        archive,
        files,
        bytes,
        free,
        keep_free,
        keep: keeping.map(|p| p.needed).map_err(why),
        remove: removing.map(|p| p.needed).map_err(why),
        resuming: false,
        restoring: false,
        folder: id,
    })
}

/// How a run ended, short of an error.
pub enum Ran {
    /// The folder was kept. These files were skipped and are absent from the archive.
    Kept { skipped: Vec<String> },
    /// Every file that could go is in the archive and out of the folder;
    /// these many are still in the folder.
    Removed { left: u64 },
    /// A pack that removes files stopped between batches.
    Paused,
    /// A pack that keeps the folder was stopped and left nothing.
    Stopped,
    /// The plan made at the start no longer fits.
    NoSpace(Box<Planned>),
    /// The files are back in the folder; these many twice.
    Restored { both: u64 },
    /// Asked to go on with an interrupted pack that is no longer there:
    /// finished, put back or its journal gone since the screen was drawn.
    /// Nothing was started.
    NothingToContinue,
    /// The folder's path names another folder than the one that was shown,
    /// such as one a link now leads to. Nothing was started.
    FolderChanged,
    /// Asked to put back the files of a pack whose journal is gone or names
    /// another folder now. Nothing was started.
    NothingToPutBack,
    /// Putting the files back stopped between two steps; finishing it goes
    /// on from there.
    RestorePaused,
    /// The password of a pack that encrypts was asked for and not given.
    /// Nothing was started.
    NoPassword,
}

/// What a run was asked to do. Only [`How::Remove`] follows the typed name;
/// [`How::Continue`] goes on with a pack the person already confirmed, so it
/// never starts one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum How {
    Keep(Format),
    Remove,
    Continue,
}

/// Counters the window reads while a run goes.
#[derive(Default)]
pub struct Counters {
    pub stop: AtomicBool,
    pub done: AtomicU64,
    pub total: AtomicU64,
}

/// Asks for the password of the pack into `archive` until `check` takes
/// one, or the person gives up: saved passwords first when Settings turns
/// them on, as an extraction does, then the prompt. Each is checked in
/// every form it may have been encrypted with, as a typed one is, and one
/// typed with "Remember this password" is saved once it is proven. Runs on
/// a worker thread.
fn ask_password(
    archive: &Path,
    check: impl Fn(&Password) -> Result<()>,
) -> Result<Option<Password>> {
    let name = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut asker = crate::password::Asker::new(&name);
    let mut wrong = false;
    loop {
        let Some(typed) = asker.ask(wrong) else {
            return Ok(None);
        };
        let Ok(password) = Password::new(&typed) else {
            wrong = true;
            continue;
        };
        match check(&password) {
            Ok(()) => {
                asker.proven(&typed);
                return Ok(Some(password));
            }
            Err(e) if e.is::<WrongPassword>() => wrong = true,
            Err(e) => return Err(e),
        }
    }
}

/// Packs `folder` into `archive`, removing each file once the engine says
/// it is safe unless `how` keeps the folder, every file encrypted with
/// `password` when one is given. Planned again first: the folder may have
/// changed since the person looked. `shown` is the folder that was planned
/// on screen; the run follows its own plan only when that plan is of the
/// same folder. Going on with a pack that encrypts asks for its password.
pub fn run(
    folder: &Path,
    shown: FolderId,
    archive: &Path,
    how: How,
    keep_free: u64,
    password: Option<String>,
    counters: &Counters,
) -> Result<Ran> {
    let password = password.as_deref().map(Password::new).transpose()?;
    let read = |n: u64| {
        counters.done.fetch_add(n, Ordering::Relaxed);
    };
    let How::Keep(format) = how else {
        let plan = remove::plan(folder, archive, &options(keep_free, password.is_some()))?;
        if plan.source_id != shown {
            return Ok(Ran::FolderChanged);
        }
        // The plan the run follows is the one checked: a journal that went
        // since the screen was drawn would otherwise make Continue start a
        // fresh pack that removes files, with no prompt.
        if how == How::Continue && !plan.resuming() {
            return Ok(Ran::NothingToContinue);
        }
        if !plan.fits() {
            return Ok(Ran::NoSpace(Box::new(self::plan(
                folder,
                Some(archive),
                keep_free,
                false,
            )?)));
        }
        // The prompt asks once and saved passwords answer it unasked, so it
        // cannot choose a password that nothing checks.
        if plan.resuming() && plan.password_is_new() {
            bail!(
                "this pack was stopped before it encrypted any file, so nothing can check its \
                 password, and a mistyped one would lock every file. Put the files back, then \
                 pack the folder again and type the password there. Nothing was modified"
            );
        }
        // Going on asks for the password it began with, checked against
        // what is packed; a new pack has the one typed on screen.
        let password = if plan.resuming() && plan.needs_password() {
            match ask_password(archive, |p| plan.check_password(p))? {
                Some(p) => Some(p),
                None => return Ok(Ran::NoPassword),
            }
        } else if plan.resuming() {
            None
        } else {
            password
        };
        counters.total.store(plan.bytes, Ordering::Relaxed);
        let mut read = read;
        let outcome = remove::run(
            plan,
            password,
            &counters.stop,
            &mut remove::Progress {
                read: &mut read,
                committed: &mut |_| {},
            },
        );
        return match outcome {
            Ok(remove::Outcome::Finished(report)) => Ok(Ran::Removed {
                left: (report.kept.len() + report.left.len()) as u64,
            }),
            Ok(remove::Outcome::Paused) => Ok(Ran::Paused),
            Err(e) => Err(e),
        };
    };
    let plan = pack::plan(folder, archive, format, password.is_some())?;
    if FolderId::of(&plan.source)? != shown {
        return Ok(Ran::FolderChanged);
    }
    if plan.needed.saturating_add(keep_free) > plan.available {
        return Ok(Ran::NoSpace(Box::new(self::plan(
            folder,
            Some(archive),
            keep_free,
            format == Format::SevenZ,
        )?)));
    }
    counters.total.store(plan.bytes, Ordering::Relaxed);
    let mut read = read;
    match pack::pack(&plan, format, password.as_ref(), &counters.stop, &mut read) {
        Ok(report) => Ok(Ran::Kept {
            skipped: report.left.into_iter().map(|(name, _)| name).collect(),
        }),
        Err(e) if e.is::<Stopped>() => Ok(Ran::Stopped),
        Err(e) => Err(e),
    }
}

/// Puts back every file an interrupted pack into `archive` took out of
/// `folder`, and removes the archive. Only when the journal there is still
/// a pack of that folder, the one `shown`: a screen drawn earlier must not
/// restore some other pack that took the archive's name since.
pub fn put_back(
    archive: &Path,
    folder: &Path,
    shown: FolderId,
    keep_free: u64,
    counters: &Counters,
) -> Result<Ran> {
    if !remove::packs_from(archive, folder) || FolderId::of(folder).ok() != Some(shown) {
        return Ok(Ran::NothingToPutBack);
    }
    let password = if remove::protected(archive) {
        match ask_password(archive, |p| remove::check_restore_password(archive, p))? {
            Some(p) => Some(p),
            None => return Ok(Ran::NoPassword),
        }
    } else {
        None
    };
    match remove::restore(
        archive,
        None,
        password.as_ref(),
        keep_free,
        &counters.stop,
        &mut || hatchzip_core::engine::Progress {
            on_bytes: Box::new(|_| {}),
            on_commit: Box::new(|_| {}),
        },
    )? {
        remove::RestoreOutcome::Finished(r) => Ok(Ran::Restored { both: r.both }),
        remove::RestoreOutcome::Paused => Ok(Ran::RestorePaused),
    }
}

/// Putting the files back into the folder `archive` was packed from was
/// started and has not completed.
pub fn restore_started(archive: &Path) -> bool {
    remove::restoring(archive)
}

/// A failed run left its journal, so continuing or putting the files back
/// is still offered.
pub fn resumable(archive: &Path) -> bool {
    let mut journal = archive.as_os_str().to_owned();
    journal.push(remove::JOURNAL_SUFFIX);
    Path::new(&journal).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn planned(free: u64, keep: Result<u64, String>, remove: Result<u64, String>) -> Planned {
        Planned {
            archive: "/p/Photos.zip".into(),
            files: 3,
            bytes: 30,
            free,
            keep_free: 10,
            keep,
            remove,
            resuming: false,
            restoring: false,
            folder: FolderId { file: 1, volume: 1 },
        }
    }

    #[test]
    fn the_reserve_counts_both_ways() {
        let p = planned(100, Ok(90), Ok(20));
        assert!(p.keep_fits(), "90 needed and 10 reserved is exactly 100");
        let p = planned(99, Ok(90), Ok(20));
        assert!(!p.keep_fits());
        assert!(p.remove_fits());
        let v = p.view(&p.keep);
        assert!(!v.fits);
        assert_eq!(v.short, "1 B");
    }

    #[test]
    fn a_refused_way_never_fits() {
        let p = planned(1000, Ok(10), Err("hard links".into()));
        assert!(!p.remove_fits());
        let v = p.view(&p.remove);
        assert!(!v.fits);
        assert_eq!(v.refusal, "hard links");
    }

    #[test]
    fn the_archive_goes_next_to_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Photos");
        std::fs::create_dir(&folder).unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        assert_eq!(default_archive(&folder), real.join("Photos.zip"));
    }

    /// Continue never takes a password nothing can check: a mistyped one, or
    /// a saved one tried unasked, would encrypt every file. The way on the
    /// message names needs none.
    #[test]
    fn a_pack_stopped_before_its_first_file_is_not_continued() {
        crate::drag::tests::state_dir();
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Photos");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("a.jpg"), b"a picture").unwrap();
        let folder = std::fs::canonicalize(&folder).unwrap();
        let archive = default_archive(&folder);
        let shown = FolderId::of(&folder).unwrap();
        // Random, so no password is in the source.
        let password = dir.path().to_string_lossy().into_owned();
        let stopped = Counters::default();
        stopped.stop.store(true, Ordering::Relaxed);
        let ran = run(
            &folder,
            shown,
            &archive,
            How::Remove,
            0,
            Some(password),
            &stopped,
        );
        assert!(matches!(ran, Ok(Ran::Paused)));

        let go = Counters::default();
        let Err(e) = run(&folder, shown, &archive, How::Continue, 0, None, &go) else {
            panic!("the pack went on");
        };
        assert!(e.to_string().contains("Put the files back"), "{e:#}");
        assert_eq!(std::fs::read(folder.join("a.jpg")).unwrap(), b"a picture");

        let back = put_back(&archive, &folder, shown, 0, &go);
        assert!(matches!(back, Ok(Ran::Restored { both: 0 })));
        assert_eq!(std::fs::read(folder.join("a.jpg")).unwrap(), b"a picture");
        assert!(!archive.exists() && !resumable(&archive));
    }
}
