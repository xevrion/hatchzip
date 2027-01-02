//! The small window behind "Extract here", "Extract to a folder", "Extract
//! files" and "Test". The right-click was the confirmation, so it starts as
//! soon as it shows, unless the space check says no. Several archives run one
//! after another, each checked just before it starts; one that fails or is
//! refused makes way for the next, and the end names what didn't complete.
//! A pause holds the rest until it is resumed. Archives the same menu entry
//! sends from other processes join the queue while it runs (see `gather`).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use anyhow::Result;
use hatchzip_core::archive;
use hatchzip_core::session::{self, Output};
use slint::{CloseRequestResponse, ComponentHandle, Timer, TimerMode};

use crate::args::{TaskArgs, TaskKind};
use crate::gather::Owner;
use crate::progress::{self, Progress};
use crate::runner::Runner;
use crate::settings::{AfterExtracting, Appearance, Existing, Settings};
use crate::task::Task;
use crate::work::{Request, Written};
use crate::{Messages, Palette, TaskWindow};

/// Where each kind of task puts the files. `None` for a test, and for files
/// whose folder is not chosen yet. "Extract to a folder" honours the default
/// destination in Settings; "Extract here" says where, so it doesn't.
pub fn output_for(kind: &TaskKind, primary: &Path, settings: &Settings) -> Option<PathBuf> {
    match kind {
        TaskKind::ExtractHere => Some(primary.parent().unwrap_or(Path::new(".")).to_path_buf()),
        TaskKind::ExtractTo => {
            let one_file = archive::detect(primary).is_some_and(archive::extracts_one_file);
            let next_to = session::default_output_detected(primary);
            Some(settings.output_for_archive(&next_to, one_file))
        }
        TaskKind::ExtractFiles(folder) => folder.clone(),
        TaskKind::Test => None,
    }
}

/// The saved destination folder "Extract to a folder" would use, when it is
/// gone. The run is refused then: going next to the archive instead is not
/// what the person set up, and this window has nowhere to ask.
pub fn missing_destination<'a>(kind: &TaskKind, settings: &'a Settings) -> Option<&'a Path> {
    match kind {
        TaskKind::ExtractTo => settings.missing_folder(),
        _ => None,
    }
}

/// How often a running queue takes archives other processes handed over.
const TAKE_EVERY: Duration = Duration::from_millis(250);

/// `queue` is the queue this process owns, which later right-clicks on the
/// same menu entry add to while it runs.
pub fn run(mut args: TaskArgs, queue: Option<Owner>) -> Result<()> {
    // The window exists before the picker so its title comes from the same
    // translated messages as the rest, and the picker still runs on the
    // thread that will show it.
    let settings = Settings::saved();
    crate::password::set_try_saved(settings.saved_passwords);
    let ui = TaskWindow::new()?;
    crate::locale::apply(settings.language.as_deref());
    // Refused before anything runs, in a dialog: this window has nowhere
    // to ask for another folder, and the main() error path shows English
    // or, with a console, nothing on screen at all.
    if let Some(dir) = missing_destination(&args.kind, &settings) {
        let text = ui
            .global::<Messages>()
            .invoke_destination_missing_settings(dir.display().to_string().into());
        eprintln!("hatchzip-gui: {text}");
        rfd::MessageDialog::new()
            .set_title("HatchZip")
            .set_description(text.as_str())
            .set_level(rfd::MessageLevel::Error)
            .set_buttons(rfd::MessageButtons::Ok)
            .show();
        return Ok(());
    }
    if args.kind == TaskKind::ExtractFiles(None) {
        let title = ui.global::<Messages>().invoke_destination_title();
        let mut dialog = rfd::FileDialog::new().set_title(title.as_str());
        if let Some(dir) = args
            .archives
            .first()
            .and_then(|a| std::path::absolute(a).ok())
            .and_then(|a| a.parent().map(Path::to_path_buf))
        {
            dialog = dialog.set_directory(dir);
        }
        // Closing the picker is how to change one's mind; nothing was read.
        let Some(folder) = dialog.pick_folder() else {
            return Ok(());
        };
        args.kind = TaskKind::ExtractFiles(Some(folder));
    }
    let (ui, start) = build_in(ui, args, settings, queue, crate::settings::file())?;
    crate::backend::when_drawn(ui.window(), start);
    ui.run()?;
    crate::settings::flush();
    Ok(())
}

/// Tells the person their archives were neither handed to the window
/// already open nor taken back to run here, so a right-click that did
/// nothing visible is never silent.
pub fn not_handed_over(archives: &[PathBuf]) -> Result<()> {
    let settings = Settings::saved();
    let ui = TaskWindow::new()?;
    crate::locale::apply(settings.language.as_deref());
    let names: Vec<String> = archives
        .iter()
        .map(|a| {
            a.file_name()
                .unwrap_or(a.as_os_str())
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let text = ui
        .global::<Messages>()
        .invoke_queue_not_handed_over(names.join(", ").into());
    eprintln!("hatchzip-gui: {text}");
    rfd::MessageDialog::new()
        .set_title("HatchZip")
        .set_description(text.as_str())
        .set_level(rfd::MessageLevel::Warning)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
    Ok(())
}

/// The task and request for one archive. The main window's reserved space
/// and verification settings apply. The archive is kept when the menu entry
/// says so or when the main window's setting does, so someone who never
/// wants archives removed gets that from every entry.
pub(crate) fn job_for(
    kind: &TaskKind,
    archive: &Path,
    keep_archive: bool,
    settings: &Settings,
) -> (Task, Request) {
    // Only resolves the path; a missing file is reported by the run itself.
    let located = session::locate(archive);
    let resume = located.as_ref().is_ok_and(|(_, paths)| paths.exists());
    let primary = located.map_or_else(|_| archive.to_path_buf(), |(p, _)| p);
    let name = primary
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let archive = archive.to_path_buf();
    match output_for(kind, &primary, settings) {
        Some(out) => (
            Task::extract(&name, Some(&out), keep_archive),
            Request::Extract {
                archive,
                // Only a folder picked for this run is the person's word. The
                // others are worked out from the archive's name, which a
                // journal planted next to it can name just as well.
                output: match kind {
                    TaskKind::ExtractFiles(_) => Output::Named(out),
                    // A single ZIP resumed outside its original set has no
                    // way to infer the set folder. The session checks the
                    // recorded choice before trusting the journal.
                    TaskKind::ExtractTo if resume => Output::Default,
                    _ => Output::Computed(out),
                },
                keep_free: settings.keep_free,
                verify_first: settings.verify_first,
                keep_archive,
                password: None,
                merge: false,
                here: *kind == TaskKind::ExtractHere,
                existing: settings.existing_files,
                only: None,
                nested: None,
                selected_parts: Vec::new(),
                skip_damaged: false,
                names: None,
            },
        ),
        None => (
            Task::test(&name),
            Request::Test {
                archive,
                password: None,
                names: None,
            },
        ),
    }
}

/// A nested archive found inside a finished extraction: next to itself in
/// its own folder, asking about existing files, and not scanned again.
/// `written` is what the run that found it wrote, which the job checks the
/// archive against again before it starts.
pub(crate) fn nested_job(
    archive: &Path,
    written: Written,
    keep_archive: bool,
    keep_free: u64,
    verify_first: bool,
) -> (Task, Request) {
    let primary = session::locate(archive).map_or_else(|_| archive.to_path_buf(), |(p, _)| p);
    let name = primary
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let out = session::default_output_detected(&primary);
    (
        Task::extract(&name, Some(&out), keep_archive),
        Request::Extract {
            archive: archive.to_path_buf(),
            output: Output::Computed(out),
            keep_free,
            verify_first,
            keep_archive,
            password: None,
            merge: false,
            here: false,
            existing: Existing::Ask,
            only: None,
            nested: Some(written),
            selected_parts: Vec::new(),
            skip_damaged: false,
            names: None,
        },
    )
}

/// The window, shown, and the function that starts the task. Nothing
/// touches an archive until that is called.
pub fn build(args: TaskArgs, settings: Settings) -> Result<(TaskWindow, impl FnOnce() + 'static)> {
    let ui = TaskWindow::new()?;
    crate::locale::apply(settings.language.as_deref());
    build_in(ui, args, settings, None, None)
}

/// The first volume of a split set stands for all of it, so selecting every
/// volume queues the set once.
fn primary(archive: &Path) -> PathBuf {
    session::locate(archive).map_or_else(
        |_| std::path::absolute(archive).unwrap_or_else(|_| archive.to_path_buf()),
        |(p, _)| p,
    )
}

/// `archives` without the ones named twice or already `pending`. An archive
/// that ran before and failed is not pending, so asking again runs it again.
fn new_archives<'a>(archives: &'a [PathBuf], pending: &[PathBuf]) -> Vec<&'a PathBuf> {
    let mut seen: HashSet<Vec<u8>> = pending
        .iter()
        .map(|a| hatchzip_core::path_key(&primary(a)))
        .collect();
    archives
        .iter()
        .filter(|a| seen.insert(hatchzip_core::path_key(&primary(a))))
        .collect()
}

fn numbered_stem(path: &Path) -> Option<&str> {
    let stem = path.file_stem()?.to_str()?;
    let prefix = stem.trim_end_matches(|c: char| c.is_ascii_digit());
    let name = prefix.trim_end_matches(['-', '_', ' ']);
    (prefix != stem && !name.chars().all(|c| c == '.' || c == ' ')).then_some(name)
}

/// Only inspect indexes when the filenames give no answer. An unreadable
/// or encrypted index cannot establish a common folder.
fn top_folder(path: &Path) -> Option<PathBuf> {
    let (primary, paths) = session::locate(path).ok()?;
    let session::State::Fresh(job, _) = session::open(
        &primary,
        &paths,
        Output::Default,
        None,
        false,
        None,
        &Default::default(),
    )
    .ok()?
    else {
        return None;
    };
    let item = job.units.iter().flat_map(|u| &u.items).next()?;
    if !session::single_root(&job)
        || (item.kind != archive::Kind::Dir && item.path.components().count() == 1)
    {
        return None;
    }
    Some(item.path.components().next()?.as_os_str().into())
}

fn export_set(archives: &[PathBuf]) -> bool {
    let Some(first) = archives.first() else {
        return false;
    };
    if archives.len() < 2
        || !archives
            .iter()
            .all(|a| a.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")))
    {
        return false;
    }
    if let Some(stem) = numbered_stem(first)
        && archives.iter().all(|a| numbered_stem(a) == Some(stem))
    {
        return true;
    }
    top_folder(first).is_some_and(|root| {
        archives[1..]
            .iter()
            .all(|a| top_folder(a).as_ref() == Some(&root))
    })
}

/// Fills a window made outside, so `run` can reach the picker's title through
/// it before the folder is known.
fn build_in(
    ui: TaskWindow,
    args: TaskArgs,
    settings: Settings,
    queue: Option<Owner>,
    history_file: Option<std::path::PathBuf>,
) -> Result<(TaskWindow, impl FnOnce() + 'static)> {
    if args.kind == TaskKind::ExtractFiles(None) {
        anyhow::bail!("no destination folder was chosen");
    }
    crate::locale::style(ui.global::<crate::Theme>());
    crate::platform::init_motion(&ui);
    ui.global::<crate::Theme>()
        .set_user_reduce_motion(settings.reduce_motion);
    if settings.appearance != Appearance::System {
        ui.global::<Palette>()
            .set_color_scheme(crate::settings_window::color_scheme(settings.appearance));
    }
    let keep = args.keep_archive || settings.keep_archive;
    // Each archive once, and never one already queued or running.
    let jobs_for = {
        let (kind, settings) = (args.kind.clone(), settings.clone());
        move |archives: &[PathBuf], pending: &[PathBuf]| -> Vec<(Task, Request)> {
            new_archives(archives, pending)
                .into_iter()
                .map(|a| job_for(&kind, a, keep, &settings))
                .collect()
        }
    };
    let jobs = jobs_for(&args.archives, &[]);
    let Some((task, _)) = jobs.first() else {
        anyhow::bail!("no archive given");
    };

    let weak = ui.as_weak();
    let icon = Progress::install(ui.window());
    let runner = Runner::install(move |task: &Task| {
        if let Some(ui) = weak.upgrade() {
            ui.set_task(crate::text::localize(task, &ui.global::<Messages>()));
            ui.set_plan(task.plan.clone());
            icon.show(ui.window(), task);
        }
    });

    if let Some(file) = history_file.filter(|_| settings.remember_runs) {
        let history = RefCell::new(settings.clone());
        runner.on_result(move |task, archive| {
            let mut state = history.borrow_mut();
            let before = state.clone();
            state.record_result(task, archive);
            if state.recent != before.recent {
                state.save_recorded(&before, &file);
            }
        });
    }
    let queue = Rc::new(RefCell::new(queue));
    let taking = Rc::new(Timer::default());
    let weak = ui.as_weak();
    {
        let (queue, taking) = (queue.clone(), taking.clone());
        runner.when_ended(move || {
            // The queue stopped, finished or paused: a later right-click
            // gets a window of its own instead of waiting behind this one.
            taking.stop();
            queue.borrow_mut().take();
            if let Some(ui) = weak.upgrade() {
                progress::ask_attention(ui.window());
            }
        });
    }
    ui.set_task(crate::text::localize(task, &ui.global::<Messages>()));
    let open_folder = settings.after_extracting == AfterExtracting::OpenFolder;
    // The folder this window's run wrote to, recorded when "Extract inside"
    // replaces the queue: the last nested task's output is a folder inside
    // it, not the one to show.
    let parent_output: Rc<RefCell<Option<PathBuf>>> = Rc::new(RefCell::new(None));
    if settings.close_when_done || open_folder {
        let (weak, r) = (ui.as_weak(), Rc::downgrade(&runner));
        let close = settings.close_when_done;
        let parent_output = parent_output.clone();
        // A nested queue runs after the parent, so "when extracted" fires
        // again; open the parent's folder only the first time.
        let folder_opened = Cell::new(false);
        runner.when_extracted(move || {
            // Several archives queued from one folder each have their own
            // output; the last one is where the run ended.
            let out = parent_output
                .borrow()
                .clone()
                .or_else(|| r.upgrade()?.task.borrow().as_ref()?.output.clone());
            if open_folder
                && let Some(out) = out
                && !folder_opened.replace(true)
            {
                crate::main_window::open_folder_or_parent(&out);
            }
            // Hiding the only window ends the app, as the close button does.
            let closes = match r.upgrade() {
                Some(r) => closes_when_done(close, r.task.borrow().as_ref()),
                None => close,
            };
            if closes && let Some(ui) = weak.upgrade() {
                let _ = ui.hide();
            }
        });
    }

    let r = runner.clone();
    ui.on_pause(move || r.pause());
    let r = runner.clone();
    ui.on_resume(move || r.retry());
    // A window that closes itself when done would show the line to nobody
    // and still use up the 30 days.
    if !settings.close_when_done && settings.support_line {
        runner.offer_thanks(hatchzip_core::support::claim);
    }
    ui.on_support(crate::main_window::open_sponsor_page);
    let r = runner.clone();
    ui.on_hide_support(move || r.hide_thanks());
    let r = runner.clone();
    ui.on_open_folder(move || {
        let task = r.task.borrow();
        if let Some(out) = task.as_ref().and_then(|t| t.output.clone()) {
            crate::main_window::open_folder_or_parent(&out);
        }
    });
    let r = runner.clone();
    let nested_ui = ui.as_weak();
    let keep = args.keep_archive || settings.keep_archive;
    let parent_output = parent_output.clone();
    ui.on_extract_inside(move || {
        // Remember the parent before the queue below replaces it.
        *parent_output.borrow_mut() = r.task.borrow().as_ref().and_then(|t| t.output.clone());
        let keep = r.task.borrow().as_ref().map_or(keep, |t| t.keeps_archive());
        let keep_free = r.keep_free().unwrap_or(settings.keep_free);
        let (nested, written) = r
            .task
            .borrow()
            .as_ref()
            .map(|t| (t.nested.clone(), t.written.clone()))
            .unwrap_or_default();
        let nested = nested
            .into_iter()
            .filter(|p| hatchzip_core::archive::nested_kind(p).is_some())
            .collect::<Vec<_>>();
        let password = r.password();
        let jobs = nested
            .iter()
            .map(|path| {
                let (task, mut request) = nested_job(
                    path,
                    written.clone(),
                    keep,
                    keep_free,
                    settings.verify_first,
                );
                if let Some(p) = &password {
                    request.set_password(p.clone());
                }
                (task, request)
            })
            .collect();
        if let Some(ui) = nested_ui.upgrade() {
            ui.set_set_count(0);
        }
        r.start_queue(jobs);
    });
    let r = runner.clone();
    ui.on_give_back(move || r.give_back());
    let r = runner.clone();
    ui.on_lower_reserve(move || r.lower_reserve());
    let r = runner.clone();
    let weak = ui.as_weak();
    ui.on_open_archive(move || {
        let Some(ui) = weak.upgrade().filter(|ui| ui.get_task().recoverable) else {
            return;
        };
        let dialog = crate::main_window::archive_dialog(ui.window(), &ui.global::<Messages>());
        // The positional argument opens the normal preview and confirmation.
        // Never forward the right-click extraction flags.
        let _ = slint::spawn_local(async move {
            if let Some(file) = dialog.pick_file().await
                && let Err(error) = crate::main_window::relaunch_target().and_then(|exe| {
                    std::process::Command::new(exe)
                        .arg("--")
                        .arg(file.path())
                        .spawn()
                })
            {
                crate::report::report(&error.into(), false);
            }
        });
    });
    let weak = ui.as_weak();
    let reserve = settings.keep_free;
    ui.on_recover(move || {
        if let Some(ui) = weak.upgrade()
            && ui.get_task().recoverable
            && let Some(archive) = r.archive()
        {
            r.recover(
                archive,
                r.keep_free().unwrap_or(reserve),
                ui.global::<Messages>()
                    .invoke_recovered_suffix()
                    .to_string(),
            );
        }
    });
    let r = runner.clone();
    ui.on_skip_damaged(move || r.skip_damaged());
    crate::password::host_in!(ui);
    crate::replace::host_in!(ui);
    let r = runner.clone();
    ui.on_dismiss(move || {
        if r.may_close() {
            let _ = slint::quit_event_loop();
        }
    });
    let r = runner.clone();
    ui.window().on_close_requested(move || {
        if r.may_close() {
            CloseRequestResponse::HideWindow
        } else {
            CloseRequestResponse::KeepWindowShown
        }
    });

    let archives: Vec<_> = jobs
        .iter()
        .map(|(_, req)| req.archive().to_owned())
        .collect();
    let detect = args.kind == TaskKind::ExtractTo && jobs.len() > 1;
    let mut destination = task.output.clone().unwrap_or_default();
    if let Some(stem) = numbered_stem(&archives[0])
        && archives.iter().all(|a| numbered_stem(a) == Some(stem))
    {
        destination.set_file_name(stem);
    }
    ui.set_set_folder(destination.display().to_string().into());
    let count = jobs.len() as i32;
    let weak = ui.as_weak();
    let jobs = RefCell::new(Some(jobs));
    ui.on_begin_set(move |merge| {
        let Some(mut jobs) = jobs.borrow_mut().take() else {
            return;
        };
        if merge {
            for (task, request) in &mut jobs {
                if let Request::Extract { output, merge, .. } = request {
                    *merge = true;
                    *output = Output::Computed(destination.clone());
                    task.set_output(&destination);
                }
            }
            // A later right-click is not part of the set that was confirmed.
            queue.borrow_mut().take();
        } else {
            runner.go_on_after_failure();
        }
        if let Some(ui) = weak.upgrade() {
            ui.set_choosing_set(false);
            if !merge {
                ui.set_set_count(0);
            }
        }
        runner.start_queue(jobs);
        if queue.borrow().is_none() {
            return;
        }
        let r = Rc::downgrade(&runner);
        let queue = queue.clone();
        let jobs_for = jobs_for.clone();
        taking.start(TimerMode::Repeated, TAKE_EVERY, move || {
            let Some(arrived) = queue.borrow().as_ref().map(Owner::take) else {
                return;
            };
            if let Some(r) = r.upgrade() {
                r.extend_queue(jobs_for(&arrived, &r.pending_archives()));
            }
        });
    });
    let weak = ui.as_weak();
    ui.show()?;
    Ok((ui, move || {
        if !detect {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_begin_set(false);
            }
            return;
        }
        std::thread::spawn(move || {
            let detected = export_set(&archives);
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if detected {
                    ui.set_set_count(count);
                    ui.set_choosing_set(true);
                } else {
                    ui.invoke_begin_set(false);
                }
            });
        });
    }))
}

/// Whether "close when done" hides the window after a finished run. A run
/// that left something to read (the damaged entries, a warning) or to act on
/// (the "Extract inside" offer) stays open, or nobody would ever see it.
fn closes_when_done(close_when_done: bool, task: Option<&Task>) -> bool {
    close_when_done
        && task.is_none_or(|t| t.damaged.is_empty() && t.warning.is_none() && t.nested.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbered_exports_need_a_shared_name_and_multiple_zips() {
        let detected =
            |paths: &[&str]| export_set(&paths.iter().map(PathBuf::from).collect::<Vec<_>>());
        assert!(detected(&[
            "takeout-20261230T000000Z-001.zip",
            "takeout-20261230T000000Z-054.ZIP"
        ]));
        assert!(!detected(&["takeout-001.zip"]));
        assert!(!detected(&["takeout-001.zip", "archive-002.zip"]));
        assert!(!detected(&["game.zip.001", "game.zip.002"]));
        assert!(!detected(&["..-001.zip", "..-002.zip"]));
        assert!(!detected(&["...-001.zip", "...-002.zip"]));
    }

    #[test]
    fn each_task_writes_where_its_menu_entry_says() {
        let primary = Path::new("/home/me/Downloads/game.7z.001");
        let s = Settings::default();
        assert_eq!(
            output_for(&TaskKind::ExtractHere, primary, &s),
            Some(PathBuf::from("/home/me/Downloads"))
        );
        assert_eq!(
            output_for(&TaskKind::ExtractTo, primary, &s),
            Some(PathBuf::from("/home/me/Downloads/game"))
        );
        let chosen = PathBuf::from("/media/usb");
        assert_eq!(
            output_for(&TaskKind::ExtractFiles(Some(chosen.clone())), primary, &s),
            Some(chosen.clone())
        );
        assert_eq!(output_for(&TaskKind::Test, primary, &s), None);

        // A default destination moves "Extract to a folder" only.
        let dir = tempfile::tempdir().unwrap();
        let s = Settings {
            destination: crate::settings::Destination::Folder,
            destination_folder: Some(dir.path().to_path_buf()),
            ..Settings::default()
        };
        assert_eq!(
            output_for(&TaskKind::ExtractTo, primary, &s),
            Some(dir.path().join("game"))
        );
        assert_eq!(
            output_for(&TaskKind::ExtractHere, primary, &s),
            Some(PathBuf::from("/home/me/Downloads"))
        );
        assert_eq!(
            output_for(&TaskKind::ExtractFiles(Some(chosen.clone())), primary, &s),
            Some(chosen)
        );
    }

    #[test]
    fn an_archive_joins_once_and_again_after_it_ran() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.zip");
        let b = dir.path().join("b.zip");
        assert_eq!(
            new_archives(&[a.clone(), b.clone(), a.clone()], &[]),
            [&a, &b]
        );
        // Still queued or running: left out.
        assert_eq!(
            new_archives(&[a.clone(), b.clone()], std::slice::from_ref(&a)),
            [&b]
        );
        // Done or failed, so no longer pending: it runs again.
        assert_eq!(
            new_archives(std::slice::from_ref(&a), std::slice::from_ref(&b)),
            [&a]
        );
    }

    #[test]
    fn a_removed_default_folder_refuses_extract_to_only() {
        let dir = tempfile::tempdir().unwrap();
        let s = Settings {
            destination: crate::settings::Destination::Folder,
            destination_folder: Some(dir.path().to_path_buf()),
            ..Settings::default()
        };
        assert_eq!(missing_destination(&TaskKind::ExtractTo, &s), None);
        let gone = dir.path().to_path_buf();
        drop(dir);
        assert_eq!(
            missing_destination(&TaskKind::ExtractTo, &s),
            Some(gone.as_path())
        );
        assert_eq!(missing_destination(&TaskKind::ExtractHere, &s), None);
        assert_eq!(missing_destination(&TaskKind::Test, &s), None);
        let chosen = TaskKind::ExtractFiles(Some(PathBuf::from("/media/usb")));
        assert_eq!(missing_destination(&chosen, &s), None);
        // Nothing saved: next to the archive, as before.
        assert_eq!(
            missing_destination(&TaskKind::ExtractTo, &Settings::default()),
            None
        );
    }

    #[test]
    fn close_when_done_waits_for_what_the_person_has_to_see() {
        let clean = Task::extract("game.zip", Some(Path::new("/games")), false);
        assert!(closes_when_done(true, Some(&clean)));
        assert!(!closes_when_done(false, Some(&clean)));

        let mut warned = Task::extract("game.zip", Some(Path::new("/games")), false);
        warned.warning = Some("could not keep the dates".into());
        assert!(!closes_when_done(true, Some(&warned)));

        let mut nested = Task::extract("game.zip", Some(Path::new("/games")), false);
        nested.nested = vec![PathBuf::from("/games/data.zip")];
        assert!(!closes_when_done(true, Some(&nested)));
    }
}
