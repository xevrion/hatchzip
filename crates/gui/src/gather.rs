//! One window for a right-click on several archives. Explorer starts the
//! menu command once per selected file, so without this each archive gets a
//! window of its own and they all extract at once, fighting over the disk.
//!
//! The first process to lock `<key>.lock` in the queue folder owns the
//! queue. Every other one writes its archives into a job file next to it and
//! waits until the owner has taken the file, then exits. The owner takes the
//! files while its window works through the queue and lets go of the lock
//! once the queue stops. A process that gets the lock after writing its job
//! file takes its own file back and becomes the owner, so a job written just
//! as an owner let go is never lost.
//!
//! Taking a job file is removing it, which only one process can do: a
//! waiting process that gives up removes its own file first, and whichever
//! removal succeeds decides who runs the archives.

use std::cell::RefCell;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};

use crate::args::{TaskArgs, TaskKind};

/// How long a process waits for the owner to take its job before it opens
/// a window of its own. The owner takes jobs every few hundred milliseconds
/// while its queue runs; one stuck in a folder picker or a message never
/// would.
const PATIENCE: Duration = Duration::from_secs(10);

/// A job file older than this was left by a process that is gone, and is
/// removed without running it: extracting an archive nobody is waiting for
/// would delete it behind the person's back.
const STALE: Duration = Duration::from_secs(60);

/// How often a waiting process looks again.
const POLL: Duration = Duration::from_millis(20);

/// With one process per selected file, the owner collects for this long
/// after the last arrival before its window starts, so the whole selection
/// is in the queue and in Explorer's order.
const QUIET: Duration = Duration::from_millis(300);

/// And never longer than this, however many keep arriving; later ones join
/// the running queue.
const QUIET_CAP: Duration = Duration::from_secs(3);

/// The queue this process runs, holding the lock until it is dropped.
pub struct Owner {
    dir: PathBuf,
    key: String,
    /// This process's own job file, when taking it back failed: its archives
    /// run here already, so `take` only tries again to remove it.
    own_job: RefCell<Option<PathBuf>>,
    _lock: File,
}

impl std::fmt::Debug for Owner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Owner({})", self.key)
    }
}

#[derive(Debug)]
pub enum Joined {
    /// This process owns the queue and runs its archives first.
    Owner(Owner),
    /// Another process took the archives; this one has nothing to do.
    HandedOff,
    /// No queue to join (the folder can't be written, a path can't be
    /// written down, or the owner never answered): run alone, as before.
    Alone,
    /// The owner never took the job, and it can't be taken back either: the
    /// owner may still take it later, so running it here could run it
    /// twice. The person is told instead.
    Stuck,
}

/// What a process started from the menu does.
#[derive(Debug)]
pub enum Started {
    /// Open the task window for these archives, owning the queue if any.
    Run(TaskArgs, Option<Owner>),
    /// Another window took the archives; exit.
    HandedOff,
    /// The archives could be neither handed over nor taken back; say so.
    Stuck(TaskArgs),
}

/// Which menu entry this is. Archives join only a queue for the same entry:
/// "Test" never joins "Extract here", and keeping the archive never joins
/// removing it.
pub fn key(task: &TaskArgs) -> String {
    let kind = match task.kind {
        TaskKind::ExtractHere => "here",
        TaskKind::ExtractTo => "to",
        TaskKind::ExtractFiles(_) => "files",
        TaskKind::Test => "test",
    };
    if task.keep_archive {
        format!("{kind}-keep")
    } else {
        kind.to_owned()
    }
}

/// Joins the queue for `task` in the user's own queue folder, never a
/// shared temporary one: a job file is an order to extract, and so to
/// delete, an archive.
pub fn start(task: TaskArgs) -> Started {
    match crate::platform::queue_dir() {
        Some(dir) => start_in(&dir, task, crate::platform::ONE_PROCESS_PER_FILE, PATIENCE),
        None => Started::Run(task, None),
    }
}

/// [`start`] in `dir`. `wait` collects the rest of a selection whose files
/// arrive one process each.
fn start_in(dir: &Path, mut task: TaskArgs, wait: bool, patience: Duration) -> Started {
    match join(dir, &key(&task), &task.archives, patience) {
        Joined::HandedOff => Started::HandedOff,
        Joined::Alone => Started::Run(task, None),
        Joined::Stuck => Started::Stuck(task),
        Joined::Owner(owner) => {
            let more = if wait {
                owner.collect(QUIET, QUIET_CAP)
            } else {
                owner.take()
            };
            task.archives.extend(more);
            // "Extract files" asks for one folder for what was selected. A
            // later right-click gets its own window and asks for its own,
            // instead of landing in the folder picked for these.
            if matches!(task.kind, TaskKind::ExtractFiles(_)) {
                return Started::Run(task, None);
            }
            Started::Run(task, Some(owner))
        }
    }
}

/// Becomes the owner of the queue `key` in `dir`, or hands `archives` to
/// the process that is. Waits at most `patience` for an owner to take them.
pub fn join(dir: &Path, key: &str, archives: &[PathBuf], patience: Duration) -> Joined {
    let Some(text) = job_text(archives) else {
        return Joined::Alone;
    };
    if crate::platform::create_config_dir(dir).is_err() {
        return Joined::Alone;
    }
    let Ok(lock) = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{key}.lock")))
    else {
        return Joined::Alone;
    };
    let mut job: Option<PathBuf> = None;
    let since = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => {
                let owner = Owner {
                    dir: dir.to_path_buf(),
                    key: key.to_owned(),
                    own_job: RefCell::new(None),
                    _lock: lock,
                };
                // Written while another owned the queue, which let go before
                // taking it: take it back, and run it as this process's own.
                return match job {
                    Some(j) => match remove_job(&j) {
                        Removal::Removed => Joined::Owner(owner),
                        // That owner took it after all, just before letting
                        // go. The lock goes with `owner` to whoever waits.
                        Removal::Gone => Joined::HandedOff,
                        // Still there, and only this process may take jobs
                        // now: it runs the archives, and never takes the file
                        // as another's.
                        Removal::Stuck => {
                            *owner.own_job.borrow_mut() = Some(j);
                            Joined::Owner(owner)
                        }
                    },
                    None => Joined::Owner(owner),
                };
            }
            Err(std::fs::TryLockError::WouldBlock) => {}
            // The file system can't lock; nothing to coordinate with.
            Err(std::fs::TryLockError::Error(_)) => {
                return match job {
                    Some(j) => withdraw(&j),
                    None => Joined::Alone,
                };
            }
        }
        match &job {
            None => match write_job(dir, key, &text) {
                Some(j) => job = Some(j),
                None => return Joined::Alone,
            },
            Some(j) => {
                if !j.exists() {
                    return Joined::HandedOff;
                }
                if since.elapsed() >= patience {
                    return withdraw(j);
                }
            }
        }
        sleep(POLL);
    }
}

/// Takes back a job nobody took. If the owner took it in the meantime, it
/// runs there. A file that can't be removed may still be taken, so its
/// archives are not run here too.
fn withdraw(job: &Path) -> Joined {
    match remove_job(job) {
        Removal::Removed => Joined::Alone,
        Removal::Gone => Joined::HandedOff,
        Removal::Stuck => Joined::Stuck,
    }
}

enum Removal {
    /// This process removed it, and so took it.
    Removed,
    /// Someone else did.
    Gone,
    /// It is still there: something else has it open, such as a virus
    /// scanner reading the new file.
    Stuck,
}

/// Removes a job file, trying again for a moment while something holds it.
fn remove_job(job: &Path) -> Removal {
    for _ in 0..25 {
        match fs::remove_file(job) {
            Ok(()) => return Removal::Removed,
            Err(e) if e.kind() == ErrorKind::NotFound => return Removal::Gone,
            Err(_) => {}
        }
        if let Ok(false) = job.try_exists() {
            return Removal::Gone;
        }
        sleep(POLL);
    }
    Removal::Stuck
}

/// One absolute path per line, since the owner may have started in another
/// folder. `None` for a path that can't be written down that way: not
/// Unicode, or with a line break in it.
fn job_text(archives: &[PathBuf]) -> Option<String> {
    let mut text = String::new();
    for a in archives {
        let a = std::path::absolute(a).ok()?;
        let a = a.to_str()?;
        if a.contains(['\n', '\r']) {
            return None;
        }
        text.push_str(a);
        text.push('\n');
    }
    Some(text)
}

/// Writes the job under a temporary name and renames it, so the owner never
/// reads half of one. Names sort in the order the jobs were written.
fn write_job(dir: &Path, key: &str, text: &str) -> Option<PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    // The clock may tick only once a microsecond, so the process and a count
    // within it keep two names written in the same tick apart.
    static WRITTEN: AtomicU64 = AtomicU64::new(0);
    let n = WRITTEN.fetch_add(1, Ordering::Relaxed);
    let name = format!("{key}.{stamp:024}-{}-{n}", std::process::id());
    let tmp = dir.join(format!("{name}.tmp"));
    let job = dir.join(format!("{name}.job"));
    let written = File::create(&tmp).and_then(|mut f| f.write_all(text.as_bytes()));
    if written.is_err() || fs::rename(&tmp, &job).is_err() {
        let _ = fs::remove_file(&tmp);
        return None;
    }
    Some(job)
}

impl Owner {
    /// The archives other processes handed over since the last call, in the
    /// order they arrived.
    pub fn take(&self) -> Vec<PathBuf> {
        let prefix = format!("{}.", self.key);
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let ours: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix))
            })
            .collect();
        let stale = |p: &Path| {
            fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > STALE)
        };
        // Half-written jobs of a process that died before renaming them.
        for tmp in ours
            .iter()
            .filter(|p| p.extension().is_some_and(|e| e == "tmp"))
        {
            if stale(tmp) {
                let _ = fs::remove_file(tmp);
            }
        }
        let own = self.own_job.borrow().clone();
        if let Some(own) = &own
            && !matches!(fs::remove_file(own), Err(e) if e.kind() != ErrorKind::NotFound)
        {
            *self.own_job.borrow_mut() = None;
        }
        let mut jobs: Vec<PathBuf> = ours
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "job"))
            .filter(|p| own.as_ref() != Some(p))
            .collect();
        jobs.sort();
        let mut archives = Vec::new();
        for job in jobs {
            let stale = stale(&job);
            let text = if stale {
                None
            } else {
                fs::read_to_string(&job).ok()
            };
            // Removing it is taking it. A process that gave up removed it
            // first, and runs its archives itself.
            if fs::remove_file(&job).is_err() {
                continue;
            }
            if let Some(text) = text {
                archives.extend(text.lines().filter(|l| !l.is_empty()).map(PathBuf::from));
            }
        }
        archives
    }

    /// Takes jobs until none has arrived for `quiet`, or for `cap` in all.
    pub fn collect(&self, quiet: Duration, cap: Duration) -> Vec<PathBuf> {
        let start = Instant::now();
        let mut last = start;
        let mut archives = Vec::new();
        while last.elapsed() < quiet && start.elapsed() < cap {
            sleep(POLL);
            let more = self.take();
            if !more.is_empty() {
                archives.extend(more);
                last = Instant::now();
            }
        }
        archives
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use super::*;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|n| std::path::absolute(n).unwrap())
            .collect()
    }

    /// Explorer's case: many processes start at once with one archive each.
    /// Exactly one owns the queue and ends up with every archive, once.
    #[test]
    fn many_starters_make_one_queue() {
        let dir = tempfile::tempdir().unwrap();
        let n = 12;
        let barrier = Arc::new(Barrier::new(n));
        let threads: Vec<_> = (0..n)
            .map(|i| {
                let dir = dir.path().to_path_buf();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mine = paths(&[&format!("archive{i}.zip")]);
                    barrier.wait();
                    match join(&dir, "here", &mine, Duration::from_secs(30)) {
                        Joined::Owner(owner) => {
                            let mut all = mine;
                            // Until every other one has been heard from.
                            let deadline = Instant::now() + Duration::from_secs(30);
                            while all.len() < n && Instant::now() < deadline {
                                all.extend(owner.collect(QUIET, QUIET_CAP));
                            }
                            Some(all)
                        }
                        Joined::HandedOff => None,
                        Joined::Alone | Joined::Stuck => {
                            panic!("archive{i} was left to run alone")
                        }
                    }
                })
            })
            .collect();
        let owners: Vec<Vec<PathBuf>> = threads
            .into_iter()
            .filter_map(|t| t.join().unwrap())
            .collect();
        assert_eq!(owners.len(), 1, "one window, not {}", owners.len());
        let mut got = owners.into_iter().next().unwrap();
        got.sort();
        let mut want: Vec<PathBuf> = (0..n)
            .map(|i| std::path::absolute(format!("archive{i}.zip")).unwrap())
            .collect();
        want.sort();
        assert_eq!(got, want);
        // Nothing left behind for a later owner to run again.
        let left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".job"))
            .collect();
        assert!(left.is_empty());
    }

    /// The real thing, across processes: this test binary started again,
    /// several times at once, each joining with one archive.
    #[test]
    fn many_processes_make_one_queue() {
        if let Ok(dir) = std::env::var("HATCHZIP_GATHER_CHILD_DIR") {
            let name = std::env::var("HATCHZIP_GATHER_CHILD_NAME").unwrap();
            let out = PathBuf::from(std::env::var("HATCHZIP_GATHER_CHILD_OUT").unwrap());
            let mine = paths(&[&name]);
            let result = match join(Path::new(&dir), "test", &mine, Duration::from_secs(30)) {
                Joined::Owner(owner) => {
                    let mut all = mine;
                    let want: usize = std::env::var("HATCHZIP_GATHER_CHILD_N")
                        .unwrap()
                        .parse()
                        .unwrap();
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while all.len() < want && Instant::now() < deadline {
                        all.extend(owner.collect(QUIET, QUIET_CAP));
                    }
                    let list: Vec<_> = all.iter().map(|p| p.to_str().unwrap()).collect();
                    format!("owner\n{}\n", list.join("\n"))
                }
                Joined::HandedOff => "handed\n".to_owned(),
                Joined::Alone | Joined::Stuck => "alone\n".to_owned(),
            };
            fs::write(out, result).unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let queue = dir.path().join("queue");
        let n = 6;
        let me = std::env::current_exe().unwrap();
        let children: Vec<_> = (0..n)
            .map(|i| {
                std::process::Command::new(&me)
                    .args([
                        "--exact",
                        "gather::tests::many_processes_make_one_queue",
                        "--nocapture",
                    ])
                    .env("HATCHZIP_GATHER_CHILD_DIR", &queue)
                    .env("HATCHZIP_GATHER_CHILD_NAME", format!("p{i}.7z"))
                    .env("HATCHZIP_GATHER_CHILD_N", n.to_string())
                    .env(
                        "HATCHZIP_GATHER_CHILD_OUT",
                        dir.path().join(format!("{i}.out")),
                    )
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for mut c in children {
            assert!(c.wait().unwrap().success());
        }
        let results: Vec<String> = (0..n)
            .map(|i| fs::read_to_string(dir.path().join(format!("{i}.out"))).unwrap())
            .collect();
        let owners: Vec<&String> = results.iter().filter(|r| r.starts_with("owner")).collect();
        assert_eq!(owners.len(), 1, "{results:?}");
        assert!(
            !results.iter().any(|r| r.starts_with("alone")),
            "{results:?}"
        );
        let mut got: Vec<&str> = owners[0].lines().skip(1).collect();
        got.sort();
        let want: Vec<PathBuf> = (0..n)
            .map(|i| std::path::absolute(format!("p{i}.7z")).unwrap())
            .collect();
        let mut want: Vec<&str> = want.iter().map(|p| p.to_str().unwrap()).collect();
        want.sort();
        assert_eq!(got, want);
    }

    /// A job written just as the owner let go is not lost: the waiting
    /// process gets the lock, takes its own job back and runs it.
    #[test]
    fn a_job_the_owner_never_took_runs_where_it_was_written() {
        let dir = tempfile::tempdir().unwrap();
        let Joined::Owner(owner) = join(dir.path(), "to", &paths(&["a.zip"]), PATIENCE) else {
            panic!("the first one owns the queue");
        };
        let path = dir.path().to_path_buf();
        let waiter = std::thread::spawn(move || join(&path, "to", &paths(&["b.zip"]), PATIENCE));
        // Until the waiter's job is there, then let go without taking it.
        let deadline = Instant::now() + Duration::from_secs(10);
        while job_count(dir.path()) == 0 && Instant::now() < deadline {
            sleep(POLL);
        }
        assert_eq!(job_count(dir.path()), 1);
        drop(owner);
        match waiter.join().unwrap() {
            Joined::Owner(owner) => assert!(owner.take().is_empty()),
            other => panic!("the waiter owns the queue now, not {other:?}"),
        }
        assert_eq!(job_count(dir.path()), 0);
    }

    /// Nobody takes the job: the process takes it back and runs alone.
    #[test]
    fn an_owner_that_never_answers_is_given_up_on() {
        let dir = tempfile::tempdir().unwrap();
        let Joined::Owner(_owner) = join(dir.path(), "here", &paths(&["a.zip"]), PATIENCE) else {
            panic!("the first one owns the queue");
        };
        let joined = join(
            dir.path(),
            "here",
            &paths(&["b.zip"]),
            Duration::from_millis(200),
        );
        assert!(matches!(joined, Joined::Alone), "{joined:?}");
        assert_eq!(job_count(dir.path()), 0);
    }

    /// "Extract files" collects the selection, then lets go before its folder
    /// picker opens: a later one gets its own window and picker instead of
    /// landing in the folder picked for the first. Other entries keep
    /// taking archives.
    #[test]
    fn a_later_extract_files_gets_its_own_window() {
        let dir = tempfile::tempdir().unwrap();
        let files = |names: &[&str]| TaskArgs {
            kind: TaskKind::ExtractFiles(None),
            archives: paths(names),
            keep_archive: false,
        };
        let Started::Run(task, queue) = start_in(dir.path(), files(&["a.zip"]), false, PATIENCE)
        else {
            panic!("the first one runs");
        };
        assert_eq!(task.archives, paths(&["a.zip"]));
        assert!(queue.is_none(), "no queue is kept while the picker is open");
        // The first window is still open (its picker showing) when this
        // one starts: it runs on its own, with its own picker.
        match start_in(dir.path(), files(&["b.zip"]), false, PATIENCE) {
            Started::Run(task, None) => assert_eq!(task.archives, paths(&["b.zip"])),
            other => panic!("a window of its own, not {other:?}"),
        }
        assert_eq!(job_count(dir.path()), 0);

        let here = |names: &[&str]| TaskArgs {
            kind: TaskKind::ExtractHere,
            archives: paths(names),
            keep_archive: false,
        };
        let Started::Run(_, Some(_owner)) = start_in(dir.path(), here(&["c.zip"]), false, PATIENCE)
        else {
            panic!("Extract here keeps its queue");
        };
        // Nobody takes it in this test, so it is taken back.
        assert!(matches!(
            start_in(
                dir.path(),
                here(&["d.zip"]),
                false,
                Duration::from_millis(200)
            ),
            Started::Run(_, None)
        ));
    }

    /// Each menu entry has its own queue.
    #[test]
    fn other_entries_do_not_join() {
        let dir = tempfile::tempdir().unwrap();
        let Joined::Owner(_here) = join(dir.path(), "here", &paths(&["a.zip"]), PATIENCE) else {
            panic!("the first one owns its queue");
        };
        assert!(matches!(
            join(dir.path(), "test", &paths(&["b.zip"]), PATIENCE),
            Joined::Owner(_)
        ));
        let task = |kind, keep_archive| TaskArgs {
            kind,
            archives: Vec::new(),
            keep_archive,
        };
        let keys = [
            key(&task(TaskKind::ExtractHere, false)),
            key(&task(TaskKind::ExtractHere, true)),
            key(&task(TaskKind::ExtractTo, false)),
            key(&task(TaskKind::ExtractFiles(None), false)),
            key(&task(TaskKind::Test, false)),
        ];
        let unique: std::collections::HashSet<_> = keys.iter().collect();
        assert_eq!(unique.len(), keys.len());
    }

    /// A job left by a process that died long ago is removed, never run.
    #[test]
    fn stale_jobs_are_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let Joined::Owner(owner) = join(dir.path(), "here", &paths(&["a.zip"]), PATIENCE) else {
            panic!("the first one owns the queue");
        };
        let old = write_job(dir.path(), "here", "/old/forgotten.zip\n").unwrap();
        let f = File::options().write(true).open(&old).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        drop(f);
        let fresh = write_job(dir.path(), "here", "/new/wanted.zip\n").unwrap();
        assert_eq!(owner.take(), [PathBuf::from("/new/wanted.zip")]);
        assert!(!old.exists() && !fresh.exists());
    }

    #[test]
    fn paths_that_cannot_be_written_down_run_alone() {
        let dir = tempfile::tempdir().unwrap();
        let odd = [PathBuf::from("/a\nb.zip")];
        assert!(matches!(
            join(dir.path(), "here", &odd, PATIENCE),
            Joined::Alone
        ));
    }

    /// A job file something else holds open can't be taken back, so its
    /// archives are left to whoever can take it, never run here as well.
    #[cfg(unix)]
    #[test]
    fn a_job_that_cannot_be_taken_back_is_not_run_twice() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let Joined::Owner(_owner) = join(dir.path(), "here", &paths(&["a.zip"]), PATIENCE) else {
            panic!("the first one owns the queue");
        };
        let path = dir.path().to_path_buf();
        let waiter = std::thread::spawn(move || {
            join(&path, "here", &paths(&["b.zip"]), Duration::from_secs(1))
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while job_count(dir.path()) == 0 && Instant::now() < deadline {
            sleep(POLL);
        }
        // Removing a file needs the folder to be writable.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let joined = waiter.join().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(joined, Joined::Stuck), "{joined:?}");
        assert_eq!(job_count(dir.path()), 1);
    }

    /// The temporary file of a process that died while writing its job.
    #[test]
    fn half_written_jobs_are_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let Joined::Owner(owner) = join(dir.path(), "here", &paths(&["a.zip"]), PATIENCE) else {
            panic!("the first one owns the queue");
        };
        let old = dir.path().join("here.1-1-0.tmp");
        let fresh = dir.path().join("here.2-1-0.tmp");
        for p in [&old, &fresh] {
            fs::write(p, "/x.zip\n").unwrap();
        }
        File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        assert!(owner.take().is_empty());
        assert!(!old.exists());
        // Maybe about to be renamed into a job.
        assert!(fresh.exists());
    }

    fn job_count(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".job"))
            .count()
    }
}
