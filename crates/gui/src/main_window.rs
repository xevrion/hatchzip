//! The main window: open an archive, see what is in it and whether it fits,
//! then extract or test it.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use hatchzip_core::archive::names::NameEncoding;
use hatchzip_core::archive::storage::{self, Reads};
use hatchzip_core::engine::{InPlaceLimit, Job};
use hatchzip_core::human;
use hatchzip_core::pack::Format;
use hatchzip_core::session::{self, Output, State, display_name};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::winit_030::WinitWindowAccessor;
use slint::{CloseRequestResponse, ComponentHandle, LogicalPosition, ModelRc, Timer, TimerMode};

use crate::backend::Drops;
use crate::drag::{self, Drag, Dragged};
use crate::entries::{self, Entries, EntriesModel};
use crate::open_entry;
use crate::progress::{self, Progress};
use crate::runner::Runner;
use crate::settings::{self, AfterExtracting, Appearance, Destination, Settings};
use crate::settings_window as sw;
use crate::task::Task;
use crate::text::{self, gb_text, parse_gb, plan_view};
use crate::work::{Request, sentence};
use crate::{
    AboutWindow, MainWindow, Messages, Mode, PackPhase, PackView, Palette, Phase, PlanView, Screen,
    SettingsWindow, TaskView, Theme, UpdateAskWindow, UpdateCommandWindow, UpdateWindow,
    WhatsNewWindow, locale, pack, platform, shell, updater, updates,
};

const REPO: &str = "https://github.com/xevrion/hatchzip";
/// What the Open dialog offers. `.r00` is the second volume of an old-style
/// RAR set and `.z01` the first part of a split ZIP; any volume opens the
/// whole set.
const ARCHIVE_EXTENSIONS: &[&str] = if hatchzip_core::archive::RAR_SUPPORTED {
    &[
        "zip", "7z", "tar", "gz", "tgz", "bz2", "tbz2", "tbz", "xz", "txz", "zst", "tzst", "rar",
        "r00", "z01", "exe", "001",
    ]
} else {
    &[
        "zip", "7z", "tar", "gz", "tgz", "bz2", "tbz2", "tbz", "xz", "txz", "zst", "tzst", "exe",
        "z01", "001",
    ]
};

/// The Linux file choosers match a filter case-sensitively, so `GAME.RAR`
/// would be hidden by `*.rar` alone.
fn picker_extensions() -> Vec<String> {
    ARCHIVE_EXTENSIONS
        .iter()
        .flat_map(|e| [e.to_string(), e.to_uppercase()])
        .collect()
}

pub(crate) fn archive_dialog(window: &slint::Window, messages: &Messages) -> rfd::AsyncFileDialog {
    rfd::AsyncFileDialog::new()
        .set_title(messages.invoke_open_archive_title().as_str())
        .add_filter(
            messages.invoke_archives_filter().as_str(),
            &picker_extensions(),
        )
        .add_filter(messages.invoke_all_files_filter().as_str(), &["*"])
        .set_parent(&window.window_handle())
}

/// An archive opened read-only for looking at. It takes no lock, so another
/// HatchZip can still extract it; extraction reopens it for writing.
struct Loaded {
    name: String,
    total: u64,
    left: Option<u64>,
    entries: Entries,
    mode: Mode,
    /// Half extracted by a run that keeps the archive.
    kept: bool,
    /// Half extracted by a run of entries chosen in the tree.
    selected: bool,
    output: PathBuf,
    job: Option<Job>,
    password: Option<String>,
    /// What a ZIP's names without the UTF-8 flag were read as, if it has
    /// any.
    names: Option<NameEncoding>,
}

struct PartSelection {
    archive: PathBuf,
    selected: Vec<PathBuf>,
    password: Option<String>,
    /// The encoding picked for a ZIP's names, detected when `None`.
    names: Option<NameEncoding>,
}

impl PartSelection {
    fn load(&mut self, reads: &Arc<Reads>) -> Result<Loaded> {
        let (primary, paths) = session::locate(&self.archive)?;
        let name = primary
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut asker = crate::password::Asker::new(&name);
        if paths.exists() {
            if let Some(state) = session::preview_relocated_volumes(
                &paths,
                &self.selected,
                &mut self.password,
                reads,
                |wrong| asker.ask(wrong),
            )? {
                if let Some(p) = &self.password {
                    asker.proven(p);
                }
                return Ok(loaded_state(state, name, self.password.clone()));
            }
            return load(&self.archive, &mut self.password, None, reads);
        }
        let state = session::open_selected_volumes_encrypted(
            &paths,
            &self.selected,
            Output::Default,
            None,
            session::VolumeOpenMode::Preview,
            &mut self.password,
            self.names,
            reads,
            |wrong| asker.ask(wrong),
        )?;
        if let Some(p) = &self.password {
            asker.proven(p);
        }
        Ok(loaded_state(state, name, self.password.clone()))
    }

    /// Opens the archive with the parts picked so far, if any.
    fn open(&mut self, reads: &Arc<Reads>) -> Result<Loaded> {
        let result = if self.selected.is_empty() {
            load(&self.archive, &mut self.password, self.names, reads)
        } else {
            self.load(reads)
        };
        result.map_err(|error| self.ends_early(error))
    }

    /// A set whose names don't say how many parts it has, found next to its
    /// first part and not reading whole, may go on in a part kept somewhere
    /// else, which is then worth asking for. With parts picked, the engine
    /// says so itself.
    fn ends_early(&self, error: anyhow::Error) -> anyhow::Error {
        use hatchzip_core::archive::{
            MissingVolume, MovedVolume, PartsEndEarly, named_format, parts_in_one_folder,
            parts_in_one_folder_only, reads_cut_short,
        };

        // Only data that ends early points at a part kept elsewhere. Damage,
        // a method or layout HatchZip refuses, a password, or a file the
        // system would not let it read say what they are, unchanged.
        if !self.selected.is_empty()
            || !reads_cut_short(&error)
            || error.is::<MissingVolume>()
            || error.is::<MovedVolume>()
            || error.is::<PartsEndEarly>()
        {
            return error;
        }
        // Only for a set whose name claims an archive format: anything else
        // named `.001` is no archive to ask more parts of.
        let Some((primary, format, next)) = session::locate(&self.archive)
            .ok()
            .filter(|(_, paths)| !paths.exists())
            .and_then(|(primary, _)| {
                let format = named_format(&primary)?;
                let next = storage::part_after_found(&primary)?;
                Some((primary, format, next))
            })
        else {
            return error;
        };
        // Its parts can't be picked from other folders, so asking for one
        // would only end in this.
        if parts_in_one_folder_only(format) {
            return error.context(parts_in_one_folder(&primary, format));
        }
        error.context(PartsEndEarly { next })
    }
}

/// Runs on a worker thread; an encrypted archive asks for its password
/// through the window. `names` is the encoding picked for a ZIP's names,
/// detected when `None`.
fn load(
    archive: &Path,
    password: &mut Option<String>,
    names: Option<NameEncoding>,
    reads: &Arc<Reads>,
) -> Result<Loaded> {
    let (primary, paths) = session::locate(archive)?;
    let file_name = primary
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut asker = crate::password::Asker::new(&file_name);
    let (state, used_password) = session::open_encrypted_noting(
        &primary,
        &paths,
        Output::Default,
        None,
        false,
        password.clone(),
        names,
        session::Volumes::default(),
        reads,
        |wrong| {
            let entered = asker.ask(wrong);
            *password = entered.clone();
            entered
        },
        |_, _| {},
    )?;
    if let Some(p) = &used_password {
        asker.proven(p);
    }
    Ok(loaded_state(state, file_name, used_password))
}

fn loaded_state(state: State, file_name: String, password: Option<String>) -> Loaded {
    let mut kept = false;
    let mut selected = false;
    let (job, mode, output, total, left) = match state {
        State::Fresh(job, out) => {
            let total = job.remaining_size();
            (Some(job), Mode::Fresh, out, total, None)
        }
        State::Resume(job, journal) => {
            let left = job.remaining_size();
            kept = journal.keep;
            selected = journal.only.is_some();
            (
                Some(job),
                Mode::Resume,
                journal.output,
                journal.total_size,
                Some(left),
            )
        }
        State::Orphan(journal) => (None, Mode::Orphan, journal.output, journal.total_size, None),
    };
    let name = match &job {
        Some(j) => display_name(j),
        None => file_name,
    };
    Loaded {
        name,
        total,
        left,
        entries: Entries::new(job.as_ref().map(entries::collect).unwrap_or_default()),
        mode,
        kept,
        selected,
        output,
        names: job.as_ref().and_then(Job::name_encoding),
        job,
        password,
    }
}

/// The rows chosen for "Extract selected…", kept while its folder picker is
/// open.
struct Only {
    paths: Vec<PathBuf>,
    /// The encoding picked when they were chosen; `None` detects it.
    names: Option<NameEncoding>,
    /// What the tree's names were read as then, which the paths are in.
    shown: Option<NameEncoding>,
}

/// The place of `names` in the encoding list, which follows
/// [`NameEncoding::ALL`]; -1 hides the list.
fn names_index(names: Option<NameEncoding>) -> i32 {
    names
        .and_then(|n| NameEncoding::ALL.iter().position(|&e| e == n))
        .map_or(-1, |i| i as i32)
}

/// Plan threads lock it while they work; the UI thread only swaps in a new
/// one, so it never waits on them.
type SharedJob = Arc<Mutex<Option<Job>>>;

/// The pack screen's password, when it is asked for, is typed and typed
/// again the same, as the Pack button needs. Checked again here.
fn password_ok(ui: &MainWindow) -> bool {
    !ui.get_pack_protect()
        || (!ui.get_pack_password().is_empty()
            && ui.get_pack_password() == ui.get_pack_password_again())
}

// Slint's plural selector is an int; the formatted count is passed separately.
fn plural_count(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

/// What the summary line under the archive name is made of, kept so it can
/// be worded again in another language.
struct Summary {
    /// The format, the entry count and the archive's size, when there is
    /// still an archive to describe.
    archive: Option<(String, usize, u64)>,
    left: Option<u64>,
    total: u64,
}

struct App {
    ui: slint::Weak<MainWindow>,
    entries: RefCell<Option<Rc<EntriesModel>>>,
    /// The copies that can be reused while the current archive is open,
    /// least recently opened first.
    open_copies: RefCell<Vec<(open_entry::Plan, open_entry::Opened)>>,
    /// Copies no longer in the cache can still be in use by a viewer.
    retained_copies: RefCell<Vec<open_entry::Opened>>,
    stop_preview: Arc<AtomicBool>,
    clipboard: RefCell<Option<drag::ClipboardFiles>>,
    runner: Rc<Runner>,
    archive: RefCell<Option<PathBuf>>,
    name: RefCell<String>,
    mode: Cell<Mode>,
    /// The half-extracted run being resumed keeps its archive.
    kept_run: Cell<bool>,
    /// ... and extracts only the entries chosen when it started.
    selected_run: Cell<bool>,
    output: RefCell<PathBuf>,
    /// Where a fresh archive goes next to itself, before the default
    /// destination in Settings applies.
    next_to: RefCell<PathBuf>,
    /// The archive opened extracts to one file, which `next_to` is the
    /// folder of, not a folder named after the archive.
    one_file: Cell<bool>,
    /// The person picked this archive's folder with Browse, so a change of
    /// the default destination leaves it alone.
    output_chosen: Cell<bool>,
    keep_free: Cell<u64>,
    /// Shared with the threads that work out the space plan.
    job: RefCell<SharedJob>,
    /// Bumped by every open, so a slow load of an old archive never
    /// overwrites a newer one.
    generation: Cell<u64>,
    /// Bumped by every open and every plan request. Kept apart from
    /// `generation` because a setting changed while an archive loads asks
    /// for a plan, and that must not throw the load away.
    plan_generation: Cell<u64>,
    about: RefCell<Option<AboutWindow>>,
    whats_new: RefCell<Option<WhatsNewWindow>>,
    update_command: RefCell<Option<UpdateCommandWindow>>,
    update_ask: RefCell<Option<UpdateAskWindow>>,
    update_window: RefCell<Option<UpdateWindow>>,
    /// The release the update window offers.
    update_release: RefCell<Option<updater::Release>>,
    /// A check or a download by the update helper is under way.
    update_busy: Cell<bool>,
    /// Update now is downloading; no job may start until it ends.
    update_installing: Cell<bool>,
    /// Help > Check for updates was chosen while a check ran, so that
    /// check's answer is shown as the manual one's would be.
    update_manual_pending: Cell<bool>,
    /// What waits for the update window: an offer while a job runs, or
    /// anything while the window shows something else.
    update_queue: RefCell<std::collections::VecDeque<UpdateShown>>,
    update_timer: Timer,
    update_hold_timer: Timer,
    /// How old this build is in months while the start screen's reminder
    /// shows, to word it again in another language.
    old_version_months: Cell<Option<u64>>,
    settings_window: RefCell<Option<SettingsWindow>>,
    /// The password that opened the current archive, for this process only.
    password: RefCell<Option<String>>,
    /// The encoding the person picked for the current archive's names, which
    /// a fresh extraction and a drag read them as; `None` while detected.
    names: Cell<Option<NameEncoding>>,
    /// What the tree's names were read as, which the list shows.
    shown_names: Cell<Option<NameEncoding>>,
    /// The pick the tree was read with, `None` when detected.
    shown_pick: Cell<Option<NameEncoding>>,
    /// A pick's reading of the names is under way.
    reading_names: Cell<bool>,
    picked_parts: RefCell<Vec<PathBuf>>,
    settings: RefCell<Settings>,
    /// Where settings are saved; `None` keeps them in memory, for tests.
    settings_file: Option<PathBuf>,
    notice_timer: Timer,
    /// Refreshes how far opening has read while the archive loads.
    loading_timer: Timer,
    /// The person changed the right-click switch, so the startup check,
    /// which may answer later, must not overwrite it.
    shell_touched: Cell<bool>,
    summary: RefCell<Option<Summary>>,
    /// The default destination's folder picker is open.
    picking: Cell<bool>,
    /// The folder it returns is still wanted: choosing "Next to the
    /// archive" or resetting while it is open turns this off.
    pick_wanted: Cell<bool>,
    /// "After extracting" opened the parent's folder for this run, so a
    /// nested queue finishing inside it doesn't open it a second time.
    folder_opened: Cell<bool>,
    /// Extract was pressed in the note on what happens after a crash, so
    /// the next call goes ahead without showing it again.
    safety_answered: Cell<bool>,
    packing: Packing,
}

/// A folder on the pack screen, and the run packing it. Apart from the
/// runner, whose task is an extraction's; only one of the two runs at a
/// time, since each starts only from a screen the other has left.
#[derive(Default)]
struct Packing {
    seven: Cell<bool>,
    folder: RefCell<Option<PathBuf>>,
    /// Picked with Browse; `None` uses the default name, or the archive an
    /// interrupted pack was going into.
    chosen: RefCell<Option<PathBuf>>,
    planned: RefCell<Option<pack::Planned>>,
    phase: Cell<PackPhase>,
    /// The engine's error after a failed run.
    message: RefCell<String>,
    /// Names omitted from the archive when keeping the folder.
    skipped: RefCell<Vec<String>>,
    /// Files still in the folder after a pack that removed the others, and
    /// files both in the folder and beside it after putting them back.
    left: Cell<u64>,
    both: Cell<u64>,
    counters: RefCell<Arc<pack::Counters>>,
    /// The run removes files: chosen with the box, or a resumed pack.
    removing: Cell<bool>,
    /// Bumped by every folder opened and every plan asked for, so a slow
    /// plan never shows over a newer one.
    generation: Cell<u64>,
    timer: Timer,
    quit_when_stopped: Cell<bool>,
}

impl Packing {
    fn running(&self) -> bool {
        matches!(
            self.phase.get(),
            PackPhase::Working | PackPhase::Pausing | PackPhase::Restoring
        )
    }
}

/// Answers the folder picker of "Extract selected…" in tests.
type FolderAnswer = Box<dyn Fn() -> Option<PathBuf>>;
type PartAnswer = Box<dyn Fn(&Path) -> Option<PathBuf>>;
/// Takes the paths of a drag out of the tree in tests.
type DragWatch = Box<dyn Fn(Vec<String>)>;
type ClipboardWatch = Box<dyn FnOnce(&[PathBuf]) -> Result<()>>;
type TestOpener = Box<dyn FnOnce(&Path) -> Result<()> + Send>;

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
    /// Answers the folder picker of "Extract selected…" instead of a dialog.
    static PICKED: RefCell<Option<FolderAnswer>> = const { RefCell::new(None) };
    /// Answers the prompt for a missing part instead of a dialog.
    static PICKED_PART: RefCell<Option<PartAnswer>> = const { RefCell::new(None) };
    /// Sees a drag out of the tree instead of the system.
    static DRAGGED: RefCell<Option<DragWatch>> = const { RefCell::new(None) };
    static CLIPBOARD: RefCell<Option<ClipboardWatch>> = const { RefCell::new(None) };
    static TEST_OPENER: RefCell<Option<TestOpener>> = const { RefCell::new(None) };
}

/// Makes "Extract selected…" take its folder from `answer` instead of
/// asking with a dialog, which a test without a display can't answer.
pub fn answer_folder_picker(answer: impl Fn() -> Option<PathBuf> + 'static) {
    PICKED.with(|p| *p.borrow_mut() = Some(Box::new(answer)));
}

/// Answers the prompt for a missing part in a test without a native dialog.
pub fn answer_part_picker(answer: impl Fn(&Path) -> Option<PathBuf> + 'static) {
    PICKED_PART.with(|p| *p.borrow_mut() = Some(Box::new(answer)));
}
/// Hands the paths of every drag out of the tree to `watch` instead of
/// starting one with the system, which a test without a display can't
/// drop anywhere.
pub fn watch_drags(watch: impl Fn(Vec<String>) + 'static) {
    DRAGGED.with(|d| *d.borrow_mut() = Some(Box::new(watch)));
}

/// Captures the next file copy without replacing the system clipboard.
#[doc(hidden)]
pub fn watch_clipboard(watch: impl FnOnce(&[PathBuf]) -> Result<()> + 'static) {
    CLIPBOARD.with(|c| *c.borrow_mut() = Some(Box::new(watch)));
}

/// Substitutes the system launcher for the next preview in a window test.
#[doc(hidden)]
pub fn watch_opened_entry(open: impl FnOnce(&Path) -> Result<()> + Send + 'static) {
    TEST_OPENER.with(|test| *test.borrow_mut() = Some(Box::new(open)));
}

/// The system's drag of entries out of the tree is over. It kept the
/// button's release from the window, which still holds the press, so the
/// release is given back where it can't click anything.
pub(crate) fn drag_ended() {
    post(|app| {
        let ui = app.ui();
        ui.set_drag_row(-1);
        ui.window().dispatch_event(WindowEvent::PointerReleased {
            position: LogicalPosition::new(-1.0, -1.0),
            button: PointerEventButton::Left,
        });
    });
}

/// Extracting entries dragged out of the tree failed; from any thread.
pub(crate) fn drag_failed(error: anyhow::Error) {
    post(move |app| {
        let ui = app.ui();
        if let Some(space) = error.downcast_ref::<drag::NoSpace>() {
            let messages = ui.global::<Messages>();
            let text = messages.invoke_task_no_space(human(space.short()).into());
            let detail =
                messages.invoke_drag_no_space_where(space.folder.display().to_string().into());
            app.notify_with_detail(&text, &detail, true);
        } else {
            app.notify(&sentence(&format!("{error:#}")), true);
        }
    });
}

/// Runs `f` on the UI thread with the app, from any thread.
fn post(f: impl FnOnce(&Rc<App>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = APP.with(|a| a.borrow().clone())
            && app.ui.upgrade().is_some()
        {
            f(&app);
        }
    });
}

/// With `pick_pack`, the window opens asking for a folder to pack.
pub fn run(archive: Option<PathBuf>, pick_pack: bool, drops: Rc<Drops>) -> Result<()> {
    let file = settings::file();
    let had_settings = file.as_deref().is_some_and(Path::exists);
    let saved = file.as_deref().map(Settings::load_from).unwrap_or_default();
    let ui = build(archive, &drops, saved, file)?;
    startup_notices(had_settings, updates::source_date(), updates::now());
    update_checks(updates::now());
    if pick_pack {
        Timer::single_shot(Duration::ZERO, || {
            with_app(|app| app.pick_pack_folder());
        });
    }
    // Opening only reads, so it needn't wait for the first frame like a
    // task does; this only arms the switch to software drawing.
    crate::backend::when_drawn(ui.window(), || {});
    std::thread::spawn(drag::clean_stale);
    let ran = ui.run();
    settings::flush();
    if let Some(app) = APP.with(|a| a.borrow_mut().take()) {
        app.close_previews();
    }
    // The file manager copies dropped entries from there; it is done by now.
    drag::cleanup();
    ran?;
    Ok(())
}

/// The window with everything wired up, and `archive` opening in the
/// background. Shown but not run, so a test can drive it. Changed settings
/// are saved to `settings_file`, if there is one.
pub fn build(
    archive: Option<PathBuf>,
    drops: &Drops,
    settings: Settings,
    settings_file: Option<PathBuf>,
) -> Result<MainWindow> {
    let ui = MainWindow::new()?;
    crate::password::set_try_saved(settings.saved_passwords);
    locale::apply(settings.language.as_deref());
    locale::style(ui.global::<Theme>());
    platform::init_motion(&ui);
    ui.global::<Theme>()
        .set_user_reduce_motion(settings.reduce_motion);
    ui.set_keep_free(gb_text(settings.keep_free).into());
    ui.set_verify_first(settings.verify_first);
    ui.set_remove_archive(!settings.keep_archive);
    ui.set_supports_rar(hatchzip_core::archive::RAR_SUPPORTED);
    ui.set_shell_menu_available(platform::shell_menu());
    ui.set_drag_out_available(platform::DRAG_OUT);
    // Left alone when it follows the system, so the style's own binding to
    // the system's setting stays in place.
    if settings.appearance != Appearance::System {
        ui.global::<Palette>()
            .set_color_scheme(sw::color_scheme(settings.appearance));
    }

    let weak = ui.as_weak();
    let icon = Progress::install(ui.window());
    let runner = Runner::install(move |task: &Task| {
        if let Some(ui) = weak.upgrade() {
            icon.show(ui.window(), task);
            // Through `show_task`: it also keeps File > Open in step with
            // whether the run is writing.
            show_task(&ui, text::localize(task, &ui.global::<Messages>()));
            // A run can stop for no space after the plan was measured. Show
            // the plan it stopped on, not the earlier one that said it fit.
            // Until a task has a plan of its own, keep the measured one.
            if task.plan.ready {
                ui.set_plan(task.plan.clone());
            }
        }
    });
    let weak = ui.as_weak();
    runner.when_ended(move || {
        if let Some(ui) = weak.upgrade() {
            progress::ask_attention(ui.window());
        }
    });
    let app = Rc::new(App {
        ui: ui.as_weak(),
        entries: RefCell::new(None),
        open_copies: RefCell::default(),
        retained_copies: RefCell::default(),
        stop_preview: Arc::new(AtomicBool::new(false)),
        clipboard: RefCell::default(),
        runner,
        archive: RefCell::new(None),
        name: RefCell::new(String::new()),
        mode: Cell::new(Mode::Fresh),
        kept_run: Cell::new(false),
        selected_run: Cell::new(false),
        output: RefCell::new(PathBuf::new()),
        next_to: RefCell::new(PathBuf::new()),
        one_file: Cell::new(false),
        output_chosen: Cell::new(false),
        keep_free: Cell::new(settings.keep_free),
        job: RefCell::default(),
        generation: Cell::new(0),
        plan_generation: Cell::new(0),
        about: RefCell::new(None),
        whats_new: RefCell::new(None),
        update_command: RefCell::new(None),
        update_ask: RefCell::new(None),
        update_window: RefCell::new(None),
        update_release: RefCell::new(None),
        update_busy: Cell::new(false),
        update_installing: Cell::new(false),
        update_manual_pending: Cell::new(false),
        update_queue: RefCell::default(),
        update_timer: Timer::default(),
        update_hold_timer: Timer::default(),
        old_version_months: Cell::new(None),
        settings_window: RefCell::new(None),
        password: RefCell::new(None),
        names: Cell::new(None),
        shown_names: Cell::new(None),
        shown_pick: Cell::new(None),
        reading_names: Cell::new(false),
        picked_parts: RefCell::default(),
        settings: RefCell::new(settings),
        settings_file,
        notice_timer: Timer::default(),
        loading_timer: Timer::default(),
        shell_touched: Cell::new(false),
        summary: RefCell::new(None),
        picking: Cell::new(false),
        pick_wanted: Cell::new(false),
        folder_opened: Cell::new(false),
        safety_answered: Cell::new(false),
        packing: Packing::default(),
    });
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));

    wire(&ui, &app);
    app.show_recent();
    app.runner.on_result(|task, archive| {
        with_app(|app| {
            let mut settings = app.settings.borrow_mut();
            let before = settings.clone();
            settings.record_result(task, archive);
            if let Some(file) = &app.settings_file {
                settings.save_recorded(&before, file);
            }
            drop(settings);
            app.show_recent();
        });
    });
    // Read when it happens, so a change in Settings counts for a run
    // already going.
    app.runner.when_extracted(|| {
        with_app(|app| {
            if app.settings.borrow().after_extracting == AfterExtracting::OpenFolder
                && !app.folder_opened.replace(true)
            {
                // The run's output, once, even when a nested queue just
                // finished in folders inside it.
                app.open_folder();
            }
        });
    });
    // Read when it happens, so turning the line off in Settings counts for a
    // run already going.
    app.runner.offer_thanks(|freed| {
        let mut on = false;
        with_app(|app| on = app.settings.borrow().support_line);
        on && hatchzip_core::support::claim(freed)
    });
    crate::password::host_in!(ui);
    crate::replace::host_in!(ui);
    if platform::shell_menu() {
        // Reading the registry or the menu folders is disk work; the box
        // fills in a moment later.
        std::thread::spawn(|| {
            let dirs = hatchzip_shell::Dirs::current();
            let mut on = dirs.as_ref().is_ok_and(hatchzip_shell::is_registered);
            // Entries from before an update that added more: installers
            // re-register on Windows, but nothing does on macOS and Linux.
            if platform::REPAIRS_SHELL_MENU
                && !on
                && dirs.as_ref().is_ok_and(hatchzip_shell::is_outdated)
            {
                on = shell::register().is_ok();
            }
            post(move |app| {
                if !app.shell_touched.get() {
                    app.ui().set_shell_menu_on(on);
                    if let Some(w) = app.settings_window.borrow().as_ref() {
                        w.set_shell_menu_on(on);
                    }
                }
            });
        });
    }
    *drops.on_drop.borrow_mut() = Some(Box::new(|path| {
        if let Some(app) = APP.with(|a| a.borrow().clone()) {
            app.open(path);
        }
    }));
    let weak = ui.as_weak();
    *drops.on_hover.borrow_mut() = Some(Box::new(move |on| {
        if let Some(ui) = weak.upgrade() {
            ui.set_drop_hover(on);
        }
    }));
    let weak = ui.as_weak();
    *drops.on_copy_key.borrow_mut() = Some(Box::new(move |on| {
        if let Some(ui) = weak.upgrade() {
            ui.set_physical_copy_key(on);
        }
    }));

    if let Some(path) = archive {
        app.open(path);
    }
    ui.show()?;
    Ok(ui)
}

/// After the window is built: the What's new window when this version is
/// newer than the last one that ran, and the reminder on the start screen
/// when this build, from `source_date`, is old at `now`. `had_settings`
/// tells an update from a version that didn't save its own number yet
/// apart from a first install.
pub fn startup_notices(had_settings: bool, source_date: Option<u64>, now: u64) {
    with_app(|app| app.startup_notices(had_settings, source_date, now));
}

/// The update helper's part at startup: how the last install ended, the
/// question whether to check for updates, asked once, and the daily check
/// when that was answered yes.
pub fn update_checks(now: u64) {
    with_app(|app| app.start_update_checks(now));
}

/// Help > Check for updates, as the menu runs it.
pub fn check_for_updates() {
    with_app(|app| app.check_for_updates());
}

/// The question whether to check for updates, once it has been asked.
pub fn update_ask_window() -> Option<UpdateAskWindow> {
    APP.with(|a| {
        a.borrow()
            .as_ref()
            .and_then(|app| app.update_ask.borrow().as_ref().map(|w| w.clone_strong()))
    })
}

/// The window offering a newer version, once it has been opened.
pub fn update_window() -> Option<UpdateWindow> {
    APP.with(|a| {
        a.borrow().as_ref().and_then(|app| {
            app.update_window
                .borrow()
                .as_ref()
                .map(|w| w.clone_strong())
        })
    })
}

/// Shows what waited for the update window, as the app does once a job
/// ends or the window closes.
pub fn update_idle() {
    with_app(|app| app.show_next_update());
}

/// Update now is downloading.
pub fn update_downloading() -> bool {
    APP.with(|a| {
        a.borrow()
            .as_ref()
            .is_some_and(|app| app.update_installing.get())
    })
}

/// The settings as they stand, for tests.
pub fn current_settings() -> Option<Settings> {
    APP.with(|a| a.borrow().as_ref().map(|app| app.settings.borrow().clone()))
}

type SharedHelper = Arc<dyn updater::Helper>;

thread_local! {
    /// Answers for the update helper in tests, on this thread.
    static FAKE_UPDATER: RefCell<Option<SharedHelper>> = const { RefCell::new(None) };
    /// Makes the app see a job running, for tests.
    static FAKE_JOB: Cell<bool> = const { Cell::new(false) };
}

/// Stands in for the update helper program in a test. Its answers are used
/// at once, on this thread, instead of from a background thread.
pub fn fake_updater(helper: impl updater::Helper + 'static) {
    FAKE_UPDATER.with(|f| *f.borrow_mut() = Some(Arc::new(helper)));
}

/// Makes the app act as if an extraction were running, in a test.
pub fn pretend_job_running(running: bool) {
    FAKE_JOB.with(|j| j.set(running));
}

/// The update helper, and whether to run it on this thread (a test's).
fn helper() -> Option<(SharedHelper, bool)> {
    if let Some(fake) = FAKE_UPDATER.with(|f| f.borrow().clone()) {
        return Some((fake, true));
    }
    platform::updater().map(|p| (Arc::new(updater::Program(p)) as SharedHelper, false))
}

/// The update helper ships with this install, and the install is one the
/// person updates by hand.
pub fn has_updater() -> bool {
    helper().is_some()
}

/// Runs `work` on a thread of its own and `then` with its result on the
/// UI thread; both on this thread when `inline`.
fn background<T: Send + 'static>(
    inline: bool,
    work: impl FnOnce() -> T + Send + 'static,
    then: impl FnOnce(T) + Send + 'static,
) {
    if inline {
        then(work());
    } else {
        std::thread::spawn(move || {
            let result = work();
            let _ = slint::invoke_from_event_loop(move || then(result));
        });
    }
}

/// The What's new window, once it has been opened.
pub fn whats_new_window() -> Option<WhatsNewWindow> {
    APP.with(|a| {
        a.borrow()
            .as_ref()
            .and_then(|app| app.whats_new.borrow().as_ref().map(|w| w.clone_strong()))
    })
}

/// The About window, once it has been opened.
pub fn about_window() -> Option<AboutWindow> {
    APP.with(|a| {
        a.borrow()
            .as_ref()
            .and_then(|app| app.about.borrow().as_ref().map(|w| w.clone_strong()))
    })
}

/// The Settings window, once it has been opened.
pub fn settings_window() -> Option<SettingsWindow> {
    APP.with(|a| {
        a.borrow().as_ref().and_then(|app| {
            app.settings_window
                .borrow()
                .as_ref()
                .map(|w| w.clone_strong())
        })
    })
}

/// What the helper starts again after installing, and replaces when the
/// install is one file: the AppImage the app runs from, not the program
/// inside its temporary mount; elsewhere the app's own program.
pub(crate) fn relaunch_target() -> std::io::Result<PathBuf> {
    platform::appimage().map_or_else(std::env::current_exe, Ok)
}

/// What the update window shows.
enum UpdateShown {
    Offer(updater::Release),
    Message(slint::SharedString, slint::SharedString),
}

/// The downloads the helper installs: the setup and the MSI on Windows,
/// the dmg on macOS, the AppImage on Linux. Anything else (the portable
/// zip) is opened in the browser instead.
fn installs_here(asset: &str) -> bool {
    ["-setup.exe", ".msi", ".dmg", ".AppImage"]
        .iter()
        .any(|end| asset.ends_with(end))
}

/// Runs `f` with the app, for callbacks of windows the app owns, which
/// would keep it alive forever if they held it.
fn with_app(f: impl FnOnce(&Rc<App>)) {
    if let Some(app) = APP.with(|a| a.borrow().clone()) {
        f(&app);
    }
}

/// How many rows "Extract selected…" takes, under the tree.
fn show_chosen(ui: &MainWindow, count: usize) {
    ui.set_selection_count(plural_count(count));
    ui.set_selection_text(
        ui.global::<Messages>()
            .invoke_selection_count(text::count(count).into(), plural_count(count)),
    );
}

fn wire(ui: &MainWindow, app: &Rc<App>) {
    ui.on_clear_recent(|| {
        with_app(|app| {
            app.change_settings(|s| s.recent.clear());
            app.show_recent();
        })
    });
    ui.on_choose_recent(|index| {
        with_app(|app| {
            if app.ui().get_screen() != Screen::Empty || !app.settings.borrow().remember_runs {
                return;
            }
            let run = app.settings.borrow().recent.get(index as usize).cloned();
            let Some(run) = run else { return };
            if run.stopped {
                // Recheck the journal and show the plan before offering Resume.
                if run.can_continue() {
                    app.open(run.archive);
                    return;
                }
                app.show_recent();
            } else if run.output.is_dir() {
                open_folder_or_parent(&run.output);
                return;
            }
            app.notify(&app.ui().global::<Messages>().invoke_recent_missing(), true);
        })
    });
    let a = app.clone();
    ui.on_navigate_entry(move |row, right| {
        let entries = a.entries.borrow();
        match (entries.as_ref(), usize::try_from(row)) {
            (Some(tree), Ok(index)) => tree.navigate(index, right) as i32,
            _ => row,
        }
    });
    let a = app.clone();
    ui.on_toggle_entry(move |row, action| {
        if let Some(tree) = a.entries.borrow().as_ref() {
            tree.toggle(
                row.max(0) as usize,
                match action {
                    1 => Some(true),
                    -1 => Some(false),
                    _ => None,
                },
            );
        }
    });
    let a = app.clone();
    ui.on_choose_entry(move |row, mode| {
        let count = match (a.entries.borrow().as_ref(), usize::try_from(row)) {
            (Some(tree), Ok(index)) => tree.choose(index, mode),
            _ => return,
        };
        show_chosen(&a.ui(), count);
    });
    let a = app.clone();
    ui.on_filter_entries(move |query| {
        let Some((count, filtering)) = a
            .entries
            .borrow()
            .as_ref()
            .map(|tree| (tree.filter(&query), tree.filtering()))
        else {
            return;
        };
        let ui = a.ui();
        ui.set_filtering(filtering);
        show_chosen(&ui, count);
    });
    let a = app.clone();
    ui.on_drag_entries(move |row| a.drag_out(row));
    let a = app.clone();
    ui.on_copy_entries(move |row, keyboard| a.copy_entries(row, keyboard));
    let a = app.clone();
    ui.on_extract_selected(move || a.extract_selected());
    let a = app.clone();
    ui.on_open_entry(move |row| a.open_entry(row));
    let a = app.clone();
    ui.on_names_chosen(move |index| a.choose_names(index));
    let a = app.clone();
    ui.on_open_archive(move || a.pick_archive());
    let a = app.clone();
    ui.on_change_output(move || a.pick_output());
    let a = app.clone();
    ui.on_keep_free_edited(move |text| a.keep_free_edited(&text));
    let a = app.clone();
    ui.on_extract(move || a.extract());
    let a = app.clone();
    ui.on_extract_inside(move || a.extract_inside());
    let a = app.clone();
    ui.on_test(move || a.test());
    let a = app.clone();
    ui.on_pause(move || a.runner.pause());
    let a = app.clone();
    // A paused or failed run doesn't count as running, so these start
    // work too, and wait like any other while an update downloads.
    ui.on_resume(move || {
        if !a.update_blocks_jobs() {
            a.runner.retry();
        }
    });
    let a = app.clone();
    ui.on_recover(move || {
        if a.update_blocks_jobs() {
            return;
        }
        let ui = a.ui();
        let path = match ui.get_screen() {
            Screen::Error if ui.get_can_recover() => a.archive.borrow().clone(),
            Screen::Opened if ui.get_task().recoverable => a.runner.archive(),
            _ => None,
        };
        if let Some(archive) = path {
            ui.set_screen(Screen::Recovery);
            a.runner.recover(
                archive,
                a.keep_free.get(),
                ui.global::<Messages>()
                    .invoke_recovered_suffix()
                    .to_string(),
            );
        }
    });
    let a = app.clone();
    ui.on_skip_damaged(move || {
        if !a.update_blocks_jobs() {
            a.runner.skip_damaged();
        }
    });
    let a = app.clone();
    ui.on_open_folder(move || a.open_folder());
    ui.on_support(open_sponsor_page);
    let a = app.clone();
    ui.on_hide_support(move || a.runner.hide_thanks());
    let a = app.clone();
    ui.on_safety_extract(move |dont_show| a.safety_answered(dont_show));
    let a = app.clone();
    ui.on_safety_cancel(move || a.ui().set_safety_shown(false));
    ui.on_safety_learn_more(open_safety_page);
    let a = app.clone();
    ui.on_back(move || a.back());
    let a = app.clone();
    ui.on_about(move || a.show_about());
    let a = app.clone();
    ui.on_check_for_updates(move || a.check_for_updates());
    let a = app.clone();
    ui.on_hide_old_version(move || a.show_old_version(None));
    let a = app.clone();
    ui.on_verify_first_toggled(move || {
        let on = a.ui().get_verify_first();
        a.set_verify_first(on);
    });
    let a = app.clone();
    ui.on_remove_archive_toggled(move || {
        let keep = !a.ui().get_remove_archive();
        a.set_keep_archive(keep);
    });
    let a = app.clone();
    ui.on_open_settings(move || a.show_settings());
    let a = app.clone();
    ui.on_give_back(move || a.give_back());
    let a = app.clone();
    ui.on_pack_folder(move || a.pick_pack_folder());
    let a = app.clone();
    ui.on_pack_format(move |seven| a.choose_pack_format(seven));
    let a = app.clone();
    ui.on_pack_change_output(move || a.pick_pack_archive());
    let a = app.clone();
    ui.on_pack_remove_toggled(move || a.show_pack());
    let a = app.clone();
    ui.on_pack_start(move || a.pack_start());
    let a = app.clone();
    ui.on_pack_confirmed(move |typed| a.pack_confirmed(&typed));
    let a = app.clone();
    ui.on_pack_confirm_cancel(move || a.ui().set_pack_confirm_shown(false));
    let a = app.clone();
    ui.on_pack_pause(move || a.pack_pause());
    let a = app.clone();
    ui.on_pack_resume(move || a.pack_launch(pack::How::Continue));
    let a = app.clone();
    ui.on_pack_put_back(move || a.pack_put_back());
    let a = app.clone();
    ui.on_pack_open_folder(move || a.pack_open_folder());
    let a = app.clone();
    ui.on_pack_back(move || a.pack_back());
    let a = app.clone();
    ui.on_quit(move || {
        if a.runner.may_close() && a.pack_may_close() {
            a.close_previews();
            let _ = slint::quit_event_loop();
        }
    });
    let a = app.clone();
    ui.window().on_close_requested(move || {
        if a.runner.may_close() && a.pack_may_close() {
            a.close_previews();
            let _ = slint::quit_event_loop();
            CloseRequestResponse::HideWindow
        } else {
            CloseRequestResponse::KeepWindowShown
        }
    });
}

impl App {
    fn ui(&self) -> MainWindow {
        self.ui.upgrade().expect("the main window outlives its app")
    }

    fn next_generation(&self) -> u64 {
        self.generation.set(self.generation.get() + 1);
        self.generation.get()
    }

    fn next_plan_generation(&self) -> u64 {
        self.plan_generation.set(self.plan_generation.get() + 1);
        self.plan_generation.get()
    }

    fn open(&self, path: PathBuf) {
        self.open_with(path, None);
    }

    /// Opens `path`, reading a ZIP's names that are not UTF-8 as `names`,
    /// or as detected when `None`. A pick is a second look at the archive
    /// already open, so the folder chosen for it stays.
    fn open_with(&self, path: PathBuf, names: Option<NameEncoding>) {
        if self.runner.running() || self.packing.running() || self.ui().get_open_entry_preparing() {
            return;
        }
        // Whatever opens next, a folder to pack or another look at an
        // archive, overtakes a reading of the names under way.
        self.reading_names.set(false);
        // A folder dropped on the window is one to pack.
        if path.is_dir() {
            self.open_pack(path);
            return;
        }
        self.invalidate_preview_cache();
        self.runner.clear_queue();
        self.runner.forget_request();
        let ui = self.ui();
        let generation = self.next_generation();
        self.next_plan_generation();
        *self.runner.task.borrow_mut() = None;
        *self.summary.borrow_mut() = None;
        show_task(&ui, TaskView::default());
        ui.set_plan(PlanView::default());
        ui.set_entries(ModelRc::default());
        ui.set_selection_count(0);
        ui.set_filtering(false);
        *self.entries.borrow_mut() = None;
        ui.set_archive_name(
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .as_ref()
                .into(),
        );
        ui.set_can_recover(false);
        ui.set_screen(Screen::Loading);
        ui.set_loading_detail("".into());
        // Opening a compressed tar reads all of it, which takes minutes for
        // a large one; say how far it has got.
        let reads = Arc::new(Reads::default());
        // The run that follows reuses what this listing measures.
        reads.remember_scans();
        let (watched, weak, start) = (reads.clone(), ui.as_weak(), Instant::now());
        self.loading_timer
            .start(TimerMode::Repeated, Duration::from_millis(100), move || {
                if let (Some(ui), Some(f)) = (weak.upgrade(), watched.fraction())
                    && f < 1.0
                    && start.elapsed() >= Duration::from_millis(500)
                {
                    ui.set_loading_detail(
                        ui.global::<Messages>()
                            .invoke_reading_archive((f * 100.0).floor() as i32),
                    );
                }
            });
        // Opening the same archive again, after a run, needn't ask again.
        let same = self.archive.borrow().as_ref() == Some(&path);
        if !same {
            ui.set_filter_text("".into());
        }
        let password = if same {
            self.password
                .borrow()
                .clone()
                .or_else(|| self.runner.password())
        } else {
            None
        };
        *self.archive.borrow_mut() = Some(path.clone());
        *self.job.borrow_mut() = SharedJob::default();
        if names.is_none() {
            self.output_chosen.set(false);
        }
        self.names.set(names);
        self.shown_names.set(None);
        ui.set_names_index(-1);

        let selected = {
            let previous = self.picked_parts.take();
            if same { previous } else { Vec::new() }
        };
        std::thread::spawn(move || {
            let mut selection = PartSelection {
                archive: path,
                selected,
                password,
                names,
            };
            let result = selection.open(&reads);
            let recoverable = selection.selected.is_empty()
                && result
                    .as_ref()
                    .is_err_and(|e| crate::recovery::offered(&selection.archive, e));
            post(move |app| app.parts_loaded(generation, selection, result, recoverable));
        });
    }

    fn parts_loaded(
        &self,
        generation: u64,
        selection: PartSelection,
        result: Result<Loaded>,
        recoverable: bool,
    ) {
        if generation != self.generation.get() {
            return;
        }
        match result {
            Err(error) => {
                use hatchzip_core::archive::{
                    MissingVolume, MovedVolume, PartsEndEarly, RAR, named_format,
                };

                // RAR volumes say themselves whether more follow; the engine's
                // advice about a next part is for the command line there.
                let rar = named_format(&storage::first_volume(&selection.archive)) == Some(RAR);
                // A part the engine knows is missing, or the one a set that
                // ends early would read next, which may not exist: the
                // archive may be damaged instead.
                let wanted = error
                    .downcast_ref::<MissingVolume>()
                    .map(|missing| (missing.expected.clone(), false))
                    .or_else(|| {
                        error
                            .downcast_ref::<MovedVolume>()
                            .map(|moved| (moved.expected.clone(), false))
                    })
                    .or_else(|| {
                        error
                            .downcast_ref::<PartsEndEarly>()
                            .filter(|_| !rar)
                            .map(|early| (early.next.clone(), true))
                    });
                self.ui().set_can_recover(
                    recoverable && wanted.as_ref().is_none_or(|(_, guessed)| *guessed),
                );
                if let Some((expected, guessed)) = wanted {
                    self.loading_timer.stop();
                    self.pick_part(generation, selection, expected, guessed.then_some(error));
                } else {
                    self.loaded(generation, Err(error));
                }
            }
            Ok(loaded) => {
                *self.picked_parts.borrow_mut() = selection.selected;
                self.loaded(generation, Ok(loaded));
            }
        }
    }

    /// `guessed` is why the archive did not open when the part asked for
    /// is only the one it would read next, shown if none is picked.
    fn pick_part(
        &self,
        generation: u64,
        selection: PartSelection,
        expected: PathBuf,
        guessed: Option<anyhow::Error>,
    ) {
        let answer = PICKED_PART.with(|p| p.borrow().as_ref().map(|answer| answer(&expected)));
        if let Some(answer) = answer {
            self.part_picked(generation, selection, expected, guessed, answer);
            return;
        }
        let ui = self.ui();
        let name = expected.file_name().unwrap_or_default().to_string_lossy();
        let title = ui
            .global::<Messages>()
            .invoke_select_part(name.as_ref().into());
        ui.set_loading_detail(title.clone());
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_title(title.as_str())
            .set_file_name(name.as_ref())
            .set_parent(&ui.window().window_handle());
        if let Some(dir) = selection
            .selected
            .last()
            .and_then(|path| path.parent())
            .or_else(|| expected.parent())
        {
            dialog = dialog.set_directory(dir);
        }
        let _ = slint::spawn_local(async move {
            let answer = dialog
                .pick_file()
                .await
                .map(|file| file.path().to_path_buf());
            if let Some(app) = APP.with(|a| a.borrow().clone()) {
                app.part_picked(generation, selection, expected, guessed, answer);
            }
        });
    }

    fn part_picked(
        &self,
        generation: u64,
        mut selection: PartSelection,
        expected: PathBuf,
        guessed: Option<anyhow::Error>,
        answer: Option<PathBuf>,
    ) {
        if generation != self.generation.get() {
            return;
        }
        // Picks are kept only for an open that succeeds: one that did not
        // may be a part of another archive with the same name, and keeping it
        // would blame every later attempt on the part asked for after it.
        let same_name = |path: &Path| {
            expected
                .file_name()
                .is_some_and(|wanted| storage::same_part_name(path, wanted))
        };
        let Some(path) = answer
            .clone()
            .filter(|path| path.is_file() && same_name(path))
        else {
            let ui = self.ui();
            if answer.is_some() {
                ui.set_can_recover(false);
            }
            ui.set_loading_detail("".into());
            let name = expected.file_name().unwrap_or_default().to_string_lossy();
            let messages = ui.global::<Messages>();
            match (answer, guessed) {
                // A file was picked, but not the part asked for: say so,
                // rather than that the part is still missing.
                (Some(wrong), _) => {
                    // A dialog hands back a file, which has a name; the
                    // whole path says as much should it not.
                    let picked = match wrong.file_name() {
                        Some(name) => name.to_string_lossy(),
                        None => wrong.to_string_lossy(),
                    };
                    ui.set_error_text(
                        messages
                            .invoke_part_wrong_file(picked.as_ref().into(), name.as_ref().into()),
                    );
                    ui.set_error_detail("".into());
                }
                // The set may have no such part: say why it did not open,
                // in the engine's words, under the advice.
                (None, Some(error)) => {
                    ui.set_error_text(messages.invoke_part_not_found(name.as_ref().into()));
                    let why: Vec<String> = error.chain().skip(1).map(|e| e.to_string()).collect();
                    ui.set_error_detail(sentence(&why.join(": ")).into());
                }
                (None, None) => {
                    ui.set_error_text(messages.invoke_part_needed(name.as_ref().into()));
                    ui.set_error_detail("".into());
                }
            }
            ui.set_screen(Screen::Error);
            return;
        };
        selection.selected.retain(|p| !same_name(p));
        selection.selected.push(path);
        self.ui().set_loading_detail("".into());
        std::thread::spawn(move || {
            let result = selection.open(&Default::default());
            post(move |app| app.parts_loaded(generation, selection, result, false));
        });
    }

    fn loaded(&self, generation: u64, result: Result<Loaded>) {
        if generation != self.generation.get() {
            return;
        }
        self.loading_timer.stop();
        let ui = self.ui();
        ui.set_loading_detail("".into());
        let loaded = match result {
            Ok(l) => l,
            Err(e) => {
                ui.set_error_text(sentence(&format!("{e:#}")).into());
                ui.set_error_detail("".into());
                // Names refused as a ZIP's were read: the list goes under
                // the error, so another reading can be tried. So it does
                // after a pick that failed for another reason, such as a
                // password prompt cancelled, to try again.
                let refused = e
                    .chain()
                    .find_map(|c| c.downcast_ref::<hatchzip_core::archive::NameRefused>())
                    .and_then(|r| r.1)
                    .or(self.names.get());
                ui.set_names_index(names_index(refused));
                ui.set_names_locked(false);
                ui.set_screen(Screen::Error);
                return;
            }
        };
        ui.set_archive_name(loaded.name.as_str().into());
        let archive = loaded.job.as_ref().map(|job| {
            (
                job.format_name.to_uppercase(),
                job.item_count(),
                job.storage.original_len(),
            )
        });
        *self.summary.borrow_mut() = Some(Summary {
            archive,
            left: loaded.left,
            total: loaded.total,
        });
        self.show_summary();
        let tree = Rc::new(EntriesModel::new(loaded.entries));
        // The same archive read again keeps what the filter box says.
        let chosen = tree.filter(&ui.get_filter_text());
        ui.set_filtering(tree.filtering());
        ui.set_entries(ModelRc::from(tree.clone()));
        *self.entries.borrow_mut() = Some(tree);
        ui.set_mode(loaded.mode);
        ui.set_relocated_parts(loaded.mode == Mode::Fresh && !self.selected_parts().is_empty());
        ui.set_kept_only(
            loaded.mode == Mode::Fresh
                && loaded
                    .job
                    .as_ref()
                    .is_some_and(Job::selected_volumes_require_keep),
        );
        ui.set_kept_run(loaded.kept);
        show_chosen(&ui, chosen);
        self.shown_names.set(loaded.names);
        self.shown_pick.set(self.names.get());
        ui.set_names_index(names_index(loaded.names));
        ui.set_names_locked(loaded.mode != Mode::Fresh);
        self.selected_run.set(loaded.selected);
        // A half-extracted archive goes on where it started, and a fresh
        // one where the person sent it before its names were read again.
        let one_file = loaded
            .job
            .as_ref()
            .is_some_and(|j| hatchzip_core::archive::extracts_one_file(j.format_name));
        self.one_file.set(one_file);
        let output = match loaded.mode {
            Mode::Fresh if self.output_chosen.get() => self.output.borrow().clone(),
            Mode::Fresh => self
                .settings
                .borrow()
                .output_for_archive(&loaded.output, one_file),
            _ => loaded.output.clone(),
        };
        ui.set_output(output.display().to_string().into());
        ui.set_screen(Screen::Opened);
        *self.name.borrow_mut() = loaded.name;
        *self.password.borrow_mut() = loaded.password;
        self.mode.set(loaded.mode);
        self.kept_run.set(loaded.kept);
        *self.next_to.borrow_mut() = loaded.output;
        *self.output.borrow_mut() = output;
        *self.job.borrow_mut() = Arc::new(Mutex::new(loaded.job));
        self.refresh_plan();
    }

    /// The encoding picked in the list, by its place in
    /// [`NameEncoding::ALL`]: the archive is read again with it, so the
    /// tree shows the names as they will be extracted. The view stays up
    /// meanwhile, so the list keeps its focus for the arrow keys, and only
    /// Extract waits for the new plan.
    fn choose_names(&self, index: i32) {
        let ui = self.ui();
        let picked = usize::try_from(index)
            .ok()
            .and_then(|i| NameEncoding::ALL.get(i))
            .copied();
        let path = self.archive.borrow().clone();
        let (Some(names), Some(path)) = (picked, path) else {
            return;
        };
        // Retry under the list on the error screen: open the archive again
        // with the pick, the same one too, as after a cancelled prompt.
        if ui.get_screen() == Screen::Error {
            self.open_with(path, Some(names));
            return;
        }
        if self.mode.get() != Mode::Fresh
            || self.runner.running()
            || self.runner.task.borrow().is_some()
            || self.packing.running()
            || ui.get_screen() != Screen::Opened
            || ui.get_open_entry_preparing()
        {
            // The list moved before this was asked; it goes back to what
            // the tree shows.
            ui.set_names_index(names_index(self.shown_names.get()));
            return;
        }
        // One reading at a time: a second would race the first for the
        // archive and for a password prompt. The list goes back to the
        // pick being read, which can be changed once it is shown.
        if self.rereading() {
            ui.set_names_index(names_index(self.names.get()));
            return;
        }
        if self.names.get() == Some(names) {
            return;
        }
        self.names.set(Some(names));
        self.reading_names.set(true);
        let generation = self.next_generation();
        self.next_plan_generation();
        ui.set_plan(PlanView::default());
        let password = self.password.borrow().clone();
        let selected = self.selected_parts();
        std::thread::spawn(move || {
            let mut selection = PartSelection {
                archive: path,
                selected,
                password,
                names: Some(names),
            };
            let result = selection.open(&Arc::default());
            post(move |app| app.names_read(generation, result));
        });
    }

    /// The archive is being read again with the encoding just picked, so the
    /// tree's names are still the earlier reading. Kept as its own flag: a
    /// pick back to the encoding shown starts a reading too, and a reading
    /// that finds no names to decode shows none at all.
    fn rereading(&self) -> bool {
        self.reading_names.get()
    }

    /// The archive read again with another encoding: shown, or, when its
    /// names can't be files in it, left as it was with a notice saying so.
    fn names_read(&self, generation: u64, result: Result<Loaded>) {
        if generation != self.generation.get() {
            return;
        }
        self.reading_names.set(false);
        let error = match result {
            Ok(loaded) => {
                // A path can now refer to a different member of the ZIP.
                self.invalidate_preview_cache();
                self.loaded(generation, Ok(loaded));
                return;
            }
            Err(e) => e,
        };
        // Back to the pick the tree was read with, `None` if it was
        // detected, not to an earlier pick whose own reading this one
        // overtook before it was shown.
        self.names.set(self.shown_pick.get());
        let ui = self.ui();
        ui.set_names_index(names_index(self.shown_names.get()));
        // Only names the pick made impossible are the encoding's fault. A
        // password asked for again and cancelled, or an archive changed or
        // gone since it was opened, says what it is.
        // The engine's reason goes under the encoding's, so it shows which
        // name could not be read.
        let reason = sentence(&format!("{error:#}"));
        if error
            .chain()
            .any(|c| c.is::<hatchzip_core::archive::NameRefused>())
        {
            let text = ui.global::<Messages>().invoke_names_unreadable();
            self.notify_with_detail(&text, &reason, true);
        } else {
            self.notify(&reason, true);
        }
        self.refresh_plan();
    }

    fn show_summary(&self) {
        let summary = self.summary.borrow();
        let Some(facts) = summary.as_ref() else {
            return;
        };
        let ui = self.ui();
        let messages = ui.global::<Messages>();
        let mut parts = Vec::new();
        if let Some((format, count, size)) = &facts.archive {
            parts.push(
                messages
                    .invoke_archive_kind(format.as_str().into())
                    .to_string(),
            );
            let entries =
                messages.invoke_entry_count(text::count(*count).into(), plural_count(*count));
            match facts.left {
                None => {
                    parts.push(human(*size));
                    parts.push(entries.to_string());
                }
                Some(left) => parts.push(
                    messages
                        .invoke_remaining_summary(human(left).into(), entries)
                        .to_string(),
                ),
            }
        }
        parts.push(
            messages
                .invoke_uncompressed_summary(human(facts.total).into())
                .to_string(),
        );
        ui.set_summary(parts.join(" \u{b7} ").into());
    }

    /// The language in Settings; `""` follows the system. Windows the
    /// right-click menu opens from now on read the saved choice too.
    fn choose_language(&self, code: &str) {
        let choice = (!code.is_empty()).then(|| code.to_string());
        self.change_settings(|s| s.language = choice.clone());
        locale::select(choice.as_deref());
        let ui = self.ui();
        locale::style(ui.global::<Theme>());
        if let Some(w) = self.settings_window.borrow().as_ref() {
            locale::style(w.global::<Theme>());
        }
        if let Some(w) = self.about.borrow().as_ref() {
            locale::style(w.global::<Theme>());
        }
        if let Some(w) = self.whats_new.borrow().as_ref() {
            locale::style(w.global::<Theme>());
        }
        if let Some(w) = self.update_command.borrow().as_ref() {
            locale::style(w.global::<Theme>());
        }
        self.show_old_version(self.old_version_months.get());
        // Text bound to @tr in the .slint files follows by itself; these were
        // worded once from Rust and would stay in the old language.
        if let Some(w) = self.settings_window.borrow().as_ref() {
            sw::show_languages(w, choice.as_deref());
        }
        self.show_summary();
        // A task's view is worded again from the task as it stands, which a
        // finished one, no longer ticking, needs. The task is not touched.
        self.runner.redraw();
        self.show_pack();
        if self.runner.task.borrow().is_none() && ui.get_screen() == Screen::Opened {
            // The plan's refusal and hint are worded when it is worked out.
            self.refresh_plan();
        }
    }

    fn refresh_plan(&self) {
        let ui = self.ui();
        if self.mode.get() == Mode::Orphan {
            ui.set_plan(PlanView {
                ready: true,
                fits: true,
                refusal: ui.global::<Messages>().invoke_no_entries(),
                ..Default::default()
            });
            return;
        }
        // The job is still the earlier reading, and a plan of it would let
        // Extract go with names the tree doesn't show yet. The new reading
        // asks for its own plan.
        if self.rereading() {
            self.next_plan_generation();
            ui.set_plan(PlanView::default());
            return;
        }
        let total = self.summary.borrow().as_ref().map(|s| s.total);
        let generation = self.next_plan_generation();
        let job = self.job.borrow().clone();
        let out = self.output.borrow().clone();
        let resuming = self.mode.get() == Mode::Resume;
        let keep = self.keeps_archive();
        let keep_free = self.keep_free.get();
        std::thread::spawn(move || {
            let job = job.lock().expect("plan thread panicked");
            let Some(job) = job.as_ref() else { return };
            let limit = job.in_place_limit();
            // Show the cost of the usable option even before the box is cleared.
            let plan = session::plan(
                job,
                &out,
                resuming,
                keep_free,
                keep || (!resuming && limit.is_some()),
            );
            let view = match plan {
                Ok(plan) => PlanView {
                    output: human(total.unwrap_or_else(|| job.remaining_size())).into(),
                    ..plan_view(&plan)
                },
                Err(e) => PlanView {
                    ready: true,
                    refusal: sentence(&format!("{e:#}")).into(),
                    ..Default::default()
                },
            };
            post(move |app| {
                if generation == app.plan_generation.get() {
                    let ui = app.ui();
                    let mut view = view;
                    if let Some((cause, detail)) = limit
                        && view.refusal.is_empty()
                    {
                        let messages = ui.global::<Messages>();
                        let reason = match cause {
                            InPlaceLimit::Volumes => messages.invoke_limit_volumes(),
                            InPlaceLimit::HardLink => messages.invoke_limit_link(),
                            InPlaceLimit::Format("rar") => messages.invoke_limit_rar(),
                            InPlaceLimit::Format("tar") => messages.invoke_limit_tar(),
                            InPlaceLimit::Format("rpm") => messages.invoke_limit_rpm(),
                            InPlaceLimit::Format("iso") => messages.invoke_limit_iso(),
                            InPlaceLimit::AmbiguousZipIndex => messages.invoke_limit_zip_index(),
                            InPlaceLimit::Format("zip") => messages.invoke_limit_zip(),
                            InPlaceLimit::Format("tar.xz" | "xz" | "tar.zst" | "zst") => {
                                messages.invoke_limit_stream()
                            }
                            _ => text::capitalise(&detail).into(),
                        };
                        view.note_in_place = Default::default();
                        if keep {
                            view.limit = reason;
                        } else {
                            view.fits = false;
                            view.refusal = messages.invoke_keep_archive_hint(reason);
                        }
                    }
                    ui.set_plan(view);
                }
            });
        });
    }

    /// A fresh archive goes the way the box says; a half-extracted one the
    /// way it started.
    fn keeps_archive(&self) -> bool {
        match self.mode.get() {
            Mode::Fresh => {
                let ui = self.ui();
                ui.get_kept_only() || !ui.get_remove_archive()
            }
            _ => self.kept_run.get(),
        }
    }

    fn keep_free_edited(&self, text: &str) {
        let ui = self.ui();
        match parse_gb(text) {
            Some(bytes) => {
                ui.set_keep_free_valid(true);
                // The other window gets the text as typed; only the one being
                // typed in may be left showing something invalid.
                if let Some(w) = self.settings_window.borrow().as_ref() {
                    w.set_keep_free(text.into());
                    w.set_keep_free_valid(true);
                }
                self.set_keep_free(bytes);
            }
            None => ui.set_keep_free_valid(false),
        }
    }

    /// The reserve, typed in the Settings window.
    fn settings_keep_free_edited(&self, text: &str) {
        let Some(w) = self
            .settings_window
            .borrow()
            .as_ref()
            .map(|w| w.clone_strong())
        else {
            return;
        };
        match parse_gb(text) {
            Some(bytes) => {
                w.set_keep_free_valid(true);
                let ui = self.ui();
                ui.set_keep_free(text.into());
                ui.set_keep_free_valid(true);
                self.set_keep_free(bytes);
            }
            None => w.set_keep_free_valid(false),
        }
    }

    fn set_keep_free(&self, bytes: u64) {
        self.keep_free.set(bytes);
        self.change_settings(|s| s.keep_free = bytes);
        self.refresh_plan();
        self.refresh_pack_plan();
    }

    fn refresh_pack_plan(&self) {
        if self.ui().get_screen() == Screen::Pack && self.packing.phase.get() == PackPhase::Idle {
            self.plan_pack();
        }
    }

    fn set_verify_first(&self, on: bool) {
        self.change_settings(|s| s.verify_first = on);
        self.ui().set_verify_first(on);
        self.show_choices();
    }

    fn set_keep_archive(&self, keep: bool) {
        self.change_settings(|s| s.keep_archive = keep);
        self.ui().set_remove_archive(!keep);
        self.show_choices();
        self.refresh_plan();
    }

    /// Brings the Settings window's controls in line with the settings.
    fn show_choices(&self) {
        if let Some(w) = self.settings_window.borrow().as_ref() {
            sw::show_choices(w, &self.settings.borrow());
        }
    }

    /// Every window, light or dark as chosen. The right-click windows read
    /// the saved choice when they open.
    fn choose_appearance(&self, appearance: Appearance) {
        self.change_settings(|s| s.appearance = appearance);
        let scheme = sw::color_scheme(appearance);
        self.ui().global::<Palette>().set_color_scheme(scheme);
        if let Some(w) = self.settings_window.borrow().as_ref() {
            w.global::<Palette>().set_color_scheme(scheme);
        }
        if let Some(w) = self.about.borrow().as_ref() {
            w.global::<Palette>().set_color_scheme(scheme);
        }
        if let Some(w) = self.whats_new.borrow().as_ref() {
            w.global::<Palette>().set_color_scheme(scheme);
        }
        if let Some(w) = self.update_command.borrow().as_ref() {
            w.global::<Palette>().set_color_scheme(scheme);
        }
        self.show_choices();
    }

    fn choose_destination(&self, destination: Destination) {
        if destination == Destination::NextToArchive {
            self.pick_wanted.set(false);
        }
        let has_folder = self.settings.borrow().destination_folder.is_some();
        if destination == Destination::Folder && !has_folder {
            // Nothing to extract into yet; the choice holds once a folder is.
            self.pick_default_folder();
            return;
        }
        self.change_settings(|s| s.destination = destination);
        self.show_choices();
        self.follow_default_destination();
    }

    fn pick_default_folder(&self) {
        self.pick_wanted.set(true);
        // A second picker would race the first; the open one answers.
        if self.picking.get() {
            return;
        }
        // Extract asks from the main window when the saved folder is gone;
        // the Settings window's Browse button asks from that window.
        let settings_window = self
            .settings_window
            .borrow()
            .as_ref()
            .map(|w| w.clone_strong());
        let mut dialog = match settings_window {
            Some(w) => rfd::AsyncFileDialog::new()
                .set_title(w.invoke_destination_title().as_str())
                .set_parent(&w.window().window_handle()),
            None => {
                let ui = self.ui();
                rfd::AsyncFileDialog::new()
                    .set_title(ui.global::<Messages>().invoke_destination_title().as_str())
                    .set_parent(&ui.window().window_handle())
            }
        };
        if let Some(dir) = self.settings.borrow().destination_folder.as_ref() {
            dialog = dialog.set_directory(dir);
        }
        self.picking.set(true);
        let _ = slint::spawn_local(async move {
            let picked = dialog.pick_folder().await;
            with_app(|app| {
                app.picking.set(false);
                if app.pick_wanted.replace(false) {
                    app.set_default_folder(picked.map(|d| d.path().to_path_buf()));
                } else {
                    app.show_choices();
                }
            });
        });
    }

    /// The folder picked for "Always in a folder". `None`, when the picker
    /// was closed, keeps whatever was there.
    fn set_default_folder(&self, folder: Option<PathBuf>) {
        if let Some(dir) = folder {
            self.change_settings(|s| {
                s.destination = Destination::Folder;
                s.destination_folder = Some(dir);
            });
            self.follow_default_destination();
        }
        // Puts the list back on "Next to the archive" if no folder came.
        self.show_choices();
    }

    /// A fresh archive the person has not sent anywhere else moves to the
    /// new default destination.
    fn follow_default_destination(&self) {
        let ui = self.ui();
        if self.mode.get() != Mode::Fresh
            || self.output_chosen.get()
            || ui.get_screen() != Screen::Opened
            || self.runner.task.borrow().is_some()
        {
            return;
        }
        let output = self
            .settings
            .borrow()
            .output_for_archive(&self.next_to.borrow(), self.one_file.get());
        ui.set_output(output.display().to_string().into());
        *self.output.borrow_mut() = output;
        self.refresh_plan();
    }

    /// Every setting back to its default and in effect, as if the app had
    /// never been set up. The right-click menu is the system's, not a
    /// setting, so it stays as it is.
    fn reset_settings(&self) {
        self.pick_wanted.set(false);
        // The version records are not choices, so Reset keeps them: the
        // notes of this version must not come back, and an update feed
        // older than one already accepted stays refused. Whether to check
        // for updates is a choice, so the app asks again.
        self.change_settings(|s| {
            *s = Settings {
                last_version: s.last_version.take(),
                old_version_shown: s.old_version_shown,
                update_checked: s.update_checked,
                update_seen: s.update_seen,
                skipped_version: s.skipped_version.take(),
                ..Settings::default()
            }
        });
        self.show_recent();
        let defaults = Settings::default();
        let ui = self.ui();
        ui.global::<Theme>()
            .set_user_reduce_motion(defaults.reduce_motion);
        ui.set_keep_free(gb_text(defaults.keep_free).into());
        ui.set_keep_free_valid(true);
        ui.set_verify_first(defaults.verify_first);
        ui.set_remove_archive(!defaults.keep_archive);
        self.keep_free.set(defaults.keep_free);
        self.choose_appearance(defaults.appearance);
        self.choose_language("");
        if let Some(w) = self.settings_window.borrow().as_ref() {
            sw::show_all(w, &defaults);
        }
        self.follow_default_destination();
        self.refresh_plan();
        self.refresh_pack_plan();
    }

    /// Opens the folder that holds the settings file, making it first if
    /// nothing was saved yet.
    fn show_settings_file(&self) {
        let Some(dir) = self
            .settings_file
            .as_ref()
            .and_then(|f| f.parent())
            .map(Path::to_path_buf)
        else {
            return;
        };
        std::thread::spawn(move || {
            if platform::create_config_dir(&dir).is_ok() {
                open_folder_or_parent(&dir);
            }
        });
    }

    fn show_settings(&self) {
        let existing = self
            .settings_window
            .borrow()
            .as_ref()
            .map(|w| w.clone_strong());
        let w = match existing {
            Some(w) => w,
            None => {
                let Ok(w) = SettingsWindow::new() else { return };
                platform::init_motion(&w);
                locale::style(w.global::<Theme>());
                let settings = self.settings.borrow().clone();
                if settings.appearance != Appearance::System {
                    w.global::<Palette>()
                        .set_color_scheme(sw::color_scheme(settings.appearance));
                }
                sw::show_all(&w, &settings);
                w.set_shell_menu_on(self.ui().get_shell_menu_on());
                w.set_settings_path(
                    self.settings_file
                        .as_ref()
                        .map(|f| f.display().to_string())
                        .unwrap_or_default()
                        .into(),
                );
                wire_settings(&w);
                *self.settings_window.borrow_mut() = Some(w.clone_strong());
                if settings.saved_passwords {
                    self.passwords(sw::PasswordAction::Count);
                }
                w
            }
        };
        let _ = w.show();
        // Opening it again brings the one already open to the front.
        w.window().with_winit_window(|w| w.focus_window());
    }

    fn show_recent(&self) {
        let settings = self.settings.borrow();
        let rows: Vec<_> = settings
            .recent
            .iter()
            .take(if settings.remember_runs { 3 } else { 0 })
            .map(|run| crate::RecentView {
                name: run
                    .archive
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .as_ref()
                    .into(),
                freed: human(run.freed).into(),
                stopped: run.stopped,
                can_continue: run.can_continue(),
            })
            .collect();
        self.ui().set_recent(ModelRc::from(rows.as_slice()));
    }

    fn change_settings(&self, f: impl FnOnce(&mut Settings)) {
        let mut settings = self.settings.borrow_mut();
        let before = settings.clone();
        f(&mut settings);
        crate::password::set_try_saved(settings.saved_passwords);
        if let Some(file) = &self.settings_file {
            settings.save(&before, file);
        }
    }

    fn saved_passwords_toggled(&self, on: bool) {
        self.change_settings(|s| s.saved_passwords = on);
        if on {
            self.passwords(sw::PasswordAction::Count);
        } else if let Some(w) = self.settings_window.borrow().as_ref() {
            // The list stays in the store, unused, until it is cleared or
            // the setting is turned on again.
            w.set_password_notice(crate::PasswordNotice::None);
        }
    }

    /// Changes or counts the saved passwords off the UI thread, and shows
    /// the outcome in the Settings window.
    fn passwords(&self, action: sw::PasswordAction) {
        if let Some(w) = self.settings_window.borrow().as_ref() {
            w.set_passwords_busy(true);
            w.set_password_notice(crate::PasswordNotice::None);
        }
        std::thread::spawn(move || {
            let (notice, count) = sw::password_action(action, None);
            post(move |app| {
                if let Some(w) = app.settings_window.borrow().as_ref() {
                    sw::show_password_outcome(w, notice, count);
                }
            });
        });
    }

    /// The right-click switch, flipped in the Settings window, which then
    /// says how it went.
    fn shell_menu_toggled(&self, on: bool) {
        self.shell_touched.set(true);
        self.ui().set_shell_menu_on(on);
        if let Some(w) = self.settings_window.borrow().as_ref() {
            w.set_shell_menu_on(on);
            w.set_shell_notice("".into());
        }
        std::thread::spawn(move || {
            let result = shell::set_menu(on);
            post(move |app| {
                let (text, bad) = match result {
                    Ok(skipped) => {
                        let ui = app.ui();
                        let messages = ui.global::<Messages>();
                        let mut text = if on {
                            messages.invoke_menu_added()
                        } else {
                            messages.invoke_menu_removed()
                        }
                        .to_string();
                        // macOS adds Quick Actions turned off; only the
                        // person may turn them on.
                        if on
                            && matches!(platform::SHELL_MENU_NAME, platform::ShellMenuName::Finder)
                        {
                            text.push(' ');
                            text.push_str(&messages.invoke_menu_added_finder());
                        }
                        // The other menus went through; say which one didn't.
                        for line in &skipped {
                            text.push(' ');
                            text.push_str(&sentence(line));
                        }
                        (text, !skipped.is_empty())
                    }
                    Err(e) => {
                        // Show the switch as it really is.
                        app.ui().set_shell_menu_on(!on);
                        if let Some(w) = app.settings_window.borrow().as_ref() {
                            w.set_shell_menu_on(!on);
                        }
                        let text = if e.is::<hatchzip_shell::NotInstalled>() {
                            app.ui()
                                .global::<Messages>()
                                .invoke_menu_move_app()
                                .to_string()
                        } else {
                            sentence(&format!("{e:#}"))
                        };
                        (text, true)
                    }
                };
                let shown_in_settings = app.settings_window.borrow().as_ref().is_some_and(|w| {
                    w.set_shell_notice(text.as_str().into());
                    w.set_shell_notice_bad(bad);
                    w.window().is_visible()
                });
                if !shown_in_settings {
                    app.notify(&text, bad);
                }
            });
        });
    }

    fn pick_pack_folder(&self) {
        if self.runner.running() || self.packing.running() {
            return;
        }
        if let Some(answer) = PICKED.with(|p| p.borrow().as_ref().map(|f| f())) {
            if let Some(folder) = answer {
                self.open_pack(folder);
            }
            return;
        }
        let ui = self.ui();
        let dialog = rfd::AsyncFileDialog::new()
            .set_title(ui.global::<Messages>().invoke_pack_folder_title().as_str())
            .set_parent(&ui.window().window_handle());
        let _ = slint::spawn_local(async move {
            if let Some(folder) = dialog.pick_folder().await {
                with_app(|app| app.open_pack(folder.path().to_path_buf()));
            }
        });
    }

    fn choose_pack_format(&self, seven: bool) {
        let ui = self.ui();
        let p = &self.packing;
        let view = ui.get_pack();
        if p.phase.get() != PackPhase::Idle
            || p.seven.get() == seven
            || view.resuming
            || view.restoring
            || ui.get_pack_confirm_shown()
            || ui.get_pack_remove()
        {
            return;
        }
        p.seven.set(seven);
        if let Some(file) = p.chosen.borrow_mut().as_mut() {
            file.set_extension(if seven { "7z" } else { "zip" });
        }
        self.plan_pack();
    }

    fn pick_pack_archive(&self) {
        let Some(planned_at) = self
            .packing
            .planned
            .borrow()
            .as_ref()
            .map(|p| p.archive.clone())
        else {
            return;
        };
        let ui = self.ui();
        let generation = self.packing.generation.get();
        let (label, extension) = if self.packing.seven.get() {
            ("7z", "7z")
        } else {
            ("ZIP", "zip")
        };
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_title(ui.global::<Messages>().invoke_pack_save_title().as_str())
            .add_filter(label, &[extension])
            .set_parent(&ui.window().window_handle());
        if let Some(name) = planned_at.file_name() {
            dialog = dialog.set_file_name(name.to_string_lossy());
        }
        if let Some(dir) = planned_at.parent() {
            dialog = dialog.set_directory(dir);
        }
        let _ = slint::spawn_local(async move {
            if let Some(file) = dialog.save_file().await {
                with_app(|app| {
                    if app.packing.phase.get() == PackPhase::Idle
                        && app.packing.generation.get() == generation
                    {
                        *app.packing.chosen.borrow_mut() =
                            Some(archive_named(file.path(), extension));
                        app.plan_pack();
                    }
                });
            }
        });
    }

    /// Shows `folder` on the pack screen and works out its plan. The folder
    /// is kept unless the person asks otherwise, every time.
    fn open_pack(&self, folder: PathBuf) {
        if self.ui().get_open_entry_preparing() {
            return;
        }
        let ui = self.ui();
        self.runner.clear_queue();
        self.runner.forget_request();
        *self.runner.task.borrow_mut() = None;
        show_task(&ui, TaskView::default());
        // An archive still opening would come back over this screen, and
        // its Extract next to a pack: what it finds is no longer wanted.
        self.next_generation();
        self.next_plan_generation();
        self.loading_timer.stop();
        *self.packing.folder.borrow_mut() = Some(folder);
        *self.packing.chosen.borrow_mut() = None;
        self.packing.seven.set(false);
        ui.set_pack_remove(false);
        ui.set_pack_protect(false);
        ui.set_pack_password("".into());
        ui.set_pack_password_again("".into());
        ui.set_pack_confirm_shown(false);
        ui.set_screen(Screen::Pack);
        self.plan_pack();
    }

    fn plan_pack(&self) {
        let Some(folder) = self.packing.folder.borrow().clone() else {
            return;
        };
        let generation = self.packing.generation.get() + 1;
        self.packing.generation.set(generation);
        *self.packing.planned.borrow_mut() = None;
        self.packing.message.borrow_mut().clear();
        self.packing.phase.set(PackPhase::Planning);
        self.show_pack();
        let chosen = self.packing.chosen.borrow().clone();
        let seven = self.packing.seven.get();
        let keep_free = self.keep_free.get();
        std::thread::spawn(move || {
            let planned = pack::plan(&folder, chosen.as_deref(), keep_free, seven)
                .map_err(|e| sentence(&format!("{e:#}")));
            post(move |app| {
                if app.packing.generation.get() != generation {
                    return;
                }
                match planned {
                    Ok(p) => {
                        *app.packing.planned.borrow_mut() = Some(p);
                    }
                    Err(e) => *app.packing.message.borrow_mut() = e,
                }
                app.packing.phase.set(PackPhase::Idle);
                app.show_pack();
            });
        });
    }

    /// Words the pack screen from the state as it stands, again after the
    /// language changed.
    fn show_pack(&self) {
        let ui = self.ui();
        let p = &self.packing;
        let Some(folder) = p.folder.borrow().clone() else {
            return;
        };
        let messages = ui.global::<Messages>();
        let planned = p.planned.borrow();
        let mut view = PackView {
            seven: p.seven.get(),
            phase: p.phase.get(),
            folder_name: folder
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .as_ref()
                .into(),
            ..Default::default()
        };
        match planned.as_ref() {
            None if p.phase.get() == PackPhase::Idle => {
                view.error = p.message.borrow().as_str().into();
            }
            None => {}
            Some(plan) => {
                view.archive = platform::shown_path(&plan.archive).into();
                view.archive_name = plan
                    .archive
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .as_ref()
                    .into();
                let files = usize::try_from(plan.files).unwrap_or(usize::MAX);
                view.files = plural_count(files);
                view.files_text = messages.invoke_pack_files(
                    human(plan.bytes).into(),
                    text::count(files).into(),
                    plural_count(files),
                );
                view.resuming = plan.resuming;
                view.free = human(plan.free).into();
                view.reserved = human(plan.keep_free).into();
                view.keep_need = plan
                    .keep
                    .as_ref()
                    .map(|n| human(*n))
                    .unwrap_or_else(|_| "-".into())
                    .into();
                view.remove_need = plan
                    .remove
                    .as_ref()
                    .map(|n| human(*n))
                    .unwrap_or_else(|_| "-".into())
                    .into();
                view.keep_plan = plan.view(&plan.keep);
                view.remove_plan = plan.view(&plan.remove);
                view.restoring = plan.restoring;
                if plan.restoring {
                    view.files_text = "".into();
                }
                // Read from the disk only when no run is going, not on every
                // tick of one.
                if !p.running() && !p.seven.get() {
                    view.resumable = pack::resumable(&plan.archive);
                    view.restoring |= matches!(p.phase.get(), PackPhase::Failed)
                        && pack::restore_started(&plan.archive);
                }
            }
        }
        if p.phase.get() == PackPhase::Failed {
            view.message = p.message.borrow().as_str().into();
        }
        let counters = p.counters.borrow();
        let done = counters.done.load(std::sync::atomic::Ordering::Relaxed);
        let total = counters.total.load(std::sync::atomic::Ordering::Relaxed);
        view.fraction = if total == 0 {
            0.0
        } else {
            (done as f64 / total as f64).min(1.0) as f32
        };
        view.amounts =
            messages.invoke_task_amounts(human(done.min(total)).into(), human(total).into());
        if view.phase == PackPhase::Done {
            if p.removing.get() {
                let left = usize::try_from(p.left.get()).unwrap_or(usize::MAX);
                view.left = plural_count(left);
                view.left_text = messages.invoke_pack_left(text::count(left).into(), view.left);
            } else {
                let skipped = p.skipped.borrow();
                view.left = plural_count(skipped.len());
                view.left_text =
                    messages.invoke_pack_skipped(text::count(skipped.len()).into(), view.left);
                view.skipped_names = skipped.join("\n").into();
            }
        }
        let both = usize::try_from(p.both.get()).unwrap_or(usize::MAX);
        view.both = plural_count(both);
        view.both_text = messages.invoke_pack_both(text::count(both).into(), plural_count(both));
        // A run that removes files says so on the screen after it, whatever
        // the box says now.
        if !matches!(p.phase.get(), PackPhase::Planning | PackPhase::Idle) {
            ui.set_pack_remove(p.removing.get());
        }
        ui.set_can_open(!p.running());
        ui.set_pack(view);
    }

    fn pack_start(&self) {
        let ui = self.ui();
        let fits = self.packing.planned.borrow().as_ref().is_some_and(|p| {
            if ui.get_pack_remove() {
                p.remove_fits()
            } else {
                p.keep_fits()
            }
        });
        if self.packing.phase.get() != PackPhase::Idle || !fits || !password_ok(&ui) {
            return;
        }
        if ui.get_pack_remove() {
            // Nothing is removed until the folder's name is typed.
            ui.set_pack_confirm_shown(true);
        } else {
            let format = if self.packing.seven.get() {
                Format::SevenZ
            } else {
                Format::Zip(pack::METHOD)
            };
            self.pack_launch(pack::How::Keep(format));
        }
    }

    fn pack_confirmed(&self, typed: &str) {
        let ui = self.ui();
        let name = self
            .packing
            .folder
            .borrow()
            .as_ref()
            .and_then(|f| f.file_name().map(|n| n.to_string_lossy().into_owned()));
        // The button is only enabled on a match; checked again here, since
        // this is the one answer that lets files be removed.
        if name.as_deref() != Some(typed) || !ui.get_pack_confirm_shown() {
            return;
        }
        ui.set_pack_confirm_shown(false);
        self.pack_launch(pack::How::Remove);
    }

    /// Starts packing, or goes on with an interrupted pack that removes
    /// files, which the engine resumes from its journal.
    fn pack_launch(&self, how: pack::How) {
        let removing = !matches!(how, pack::How::Keep(_));
        if self.packing.seven.get() && removing {
            return;
        }
        if self.packing.running() || self.runner.running() || self.update_blocks_jobs() {
            return;
        }
        let (Some(folder), Some((archive, shown))) = (
            self.packing.folder.borrow().clone(),
            self.packing
                .planned
                .borrow()
                .as_ref()
                .map(|p| (p.archive.clone(), p.folder)),
        ) else {
            return;
        };
        let counters = Arc::new(pack::Counters::default());
        *self.packing.counters.borrow_mut() = counters.clone();
        self.packing.removing.set(removing);
        self.packing.phase.set(PackPhase::Working);
        self.show_pack();
        self.packing
            .timer
            .start(TimerMode::Repeated, Duration::from_millis(100), || {
                with_app(|app| app.show_pack());
            });
        let keep_free = self.keep_free.get();
        // Only a new pack takes the password typed on screen; going on with
        // one asks for the password it began with. Cleared from the screen
        // once the run has it.
        let ui = self.ui();
        let password = (how != pack::How::Continue && ui.get_pack_protect())
            .then(|| ui.get_pack_password().to_string());
        ui.set_pack_password("".into());
        ui.set_pack_password_again("".into());
        ui.set_pack_protect(false);
        std::thread::spawn(move || {
            let ran = pack::run(
                &folder, shown, &archive, how, keep_free, password, &counters,
            );
            post(move |app| app.pack_ended(ran));
        });
    }

    fn pack_ended(&self, ran: anyhow::Result<pack::Ran>) {
        let p = &self.packing;
        p.timer.stop();
        match ran {
            Ok(pack::Ran::Kept { skipped }) => {
                *p.skipped.borrow_mut() = skipped;
                p.phase.set(PackPhase::Done);
            }
            Ok(pack::Ran::Removed { left }) => {
                p.left.set(left);
                p.phase.set(PackPhase::Done);
            }
            // Nothing was started: back to a fresh plan of the folder as it
            // is now, keeping it, so removing files again means the box and
            // the prompt. A restore that stopped is planned again too, and
            // the folder opens on finishing it.
            Ok(
                ran @ (pack::Ran::NothingToContinue
                | pack::Ran::FolderChanged
                | pack::Ran::NothingToPutBack
                | pack::Ran::RestorePaused
                | pack::Ran::NoPassword),
            ) => {
                if p.quit_when_stopped.get() {
                    let _ = slint::quit_event_loop();
                    return;
                }
                let ui = self.ui();
                let messages = ui.global::<Messages>();
                match ran {
                    pack::Ran::FolderChanged => {
                        self.notify(&messages.invoke_pack_folder_changed(), true);
                    }
                    pack::Ran::NothingToPutBack => {
                        self.notify(&messages.invoke_pack_nothing_to_put_back(), true);
                    }
                    _ => {}
                }
                self.ui().set_pack_remove(false);
                self.plan_pack();
                return;
            }
            Ok(pack::Ran::Paused) => p.phase.set(PackPhase::Paused),
            Ok(pack::Ran::Stopped) => p.phase.set(PackPhase::Stopped),
            Ok(pack::Ran::Restored { both }) => {
                p.both.set(both);
                p.phase.set(PackPhase::Restored);
            }
            Ok(pack::Ran::NoSpace(planned)) => {
                // The panel shows by how much; the run never started.
                *p.planned.borrow_mut() = Some(*planned);
                p.message.borrow_mut().clear();
                p.phase.set(PackPhase::Failed);
            }
            Err(e) => {
                *p.message.borrow_mut() = sentence(&format!("{e:#}"));
                p.phase.set(PackPhase::Failed);
            }
        }
        self.show_pack();
        if p.quit_when_stopped.get() {
            let _ = slint::quit_event_loop();
        }
    }

    fn pack_pause(&self) {
        let p = &self.packing;
        if p.phase.get() != PackPhase::Working {
            return;
        }
        p.counters
            .borrow()
            .stop
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if p.removing.get() {
            p.phase.set(PackPhase::Pausing);
            self.show_pack();
        }
    }

    fn pack_put_back(&self) {
        if self.packing.seven.get() || self.packing.running() || self.runner.running() {
            return;
        }
        let (Some(folder), Some((archive, shown))) = (
            self.packing.folder.borrow().clone(),
            self.packing
                .planned
                .borrow()
                .as_ref()
                .map(|p| (p.archive.clone(), p.folder)),
        ) else {
            return;
        };
        let counters = Arc::new(pack::Counters::default());
        *self.packing.counters.borrow_mut() = counters.clone();
        self.packing.removing.set(true);
        self.packing.phase.set(PackPhase::Restoring);
        self.show_pack();
        let keep_free = self.keep_free.get();
        std::thread::spawn(move || {
            let ran = pack::put_back(&archive, &folder, shown, keep_free, &counters);
            post(move |app| app.pack_ended(ran));
        });
    }

    fn pack_open_folder(&self) {
        let folder = match self.packing.phase.get() {
            PackPhase::Restored => self.packing.folder.borrow().clone(),
            _ => self
                .packing
                .planned
                .borrow()
                .as_ref()
                .and_then(|p| p.archive.parent().map(Path::to_path_buf)),
        };
        if let Some(folder) = folder {
            open_folder_or_parent(&folder);
        }
    }

    fn pack_back(&self) {
        if self.packing.running() {
            return;
        }
        // Whatever ran, the folder may have changed: look again.
        let back_to_plan = matches!(
            self.packing.phase.get(),
            PackPhase::Paused | PackPhase::Failed | PackPhase::Stopped
        ) && self
            .packing
            .folder
            .borrow()
            .as_ref()
            .is_some_and(|f| f.is_dir());
        if back_to_plan {
            self.plan_pack();
            return;
        }
        self.packing
            .generation
            .set(self.packing.generation.get() + 1);
        *self.packing.folder.borrow_mut() = None;
        *self.packing.planned.borrow_mut() = None;
        self.packing.skipped.borrow_mut().clear();
        let ui = self.ui();
        ui.set_pack(PackView::default());
        self.show_recent();
        ui.set_screen(Screen::Empty);
    }

    /// Like the runner's: a pack that is writing stops first, and the app
    /// quits once it has.
    fn pack_may_close(&self) -> bool {
        if !self.packing.running() {
            return true;
        }
        self.packing.quit_when_stopped.set(true);
        self.packing
            .counters
            .borrow()
            .stop
            .store(true, std::sync::atomic::Ordering::Relaxed);
        false
    }

    /// A short message at the bottom of the window that goes away by itself.
    fn notify(&self, text: &str, bad: bool) {
        self.notify_with_detail(text, "", bad);
    }

    /// [`Self::notify`], with `detail` in a smaller line under `text`.
    fn notify_with_detail(&self, text: &str, detail: &str, bad: bool) {
        let ui = self.ui();
        ui.set_notice(text.into());
        ui.set_notice_detail(detail.into());
        ui.set_notice_bad(bad);
        let weak = ui.as_weak();
        self.notice_timer
            .start(TimerMode::SingleShot, Duration::from_secs(6), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_notice("".into());
                    ui.set_notice_detail("".into());
                }
            });
    }

    fn pick_archive(&self) {
        if self.runner.running() {
            return;
        }
        let ui = self.ui();
        let mut dialog = archive_dialog(ui.window(), &ui.global::<Messages>());
        if let Some(dir) = self.archive.borrow().as_ref().and_then(|a| a.parent()) {
            dialog = dialog.set_directory(dir);
        }
        let _ = slint::spawn_local(async move {
            if let Some(file) = dialog.pick_file().await
                && let Some(app) = APP.with(|a| a.borrow().clone())
            {
                app.open(file.path().to_path_buf());
            }
        });
    }

    fn pick_output(&self) {
        let ui = self.ui();
        let current = self.output.borrow().clone();
        // The default output doesn't exist yet; its parent always does, and
        // looking that up needs no disk access on this thread.
        let start = current.parent();
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_title(ui.global::<Messages>().invoke_destination_title().as_str())
            .set_parent(&ui.window().window_handle());
        if let Some(dir) = start {
            dialog = dialog.set_directory(dir);
        }
        let _ = slint::spawn_local(async move {
            if let Some(dir) = dialog.pick_folder().await
                && let Some(app) = APP.with(|a| a.borrow().clone())
            {
                app.set_output(dir.path().to_path_buf());
            }
        });
    }

    fn set_output(&self, dir: PathBuf) {
        self.output_chosen.set(true);
        self.ui().set_output(dir.display().to_string().into());
        *self.output.borrow_mut() = dir;
        self.refresh_plan();
    }

    fn extract(&self) {
        // One run at a time in a window: a pack is one. Nor while the names
        // are being read again: the tree doesn't show the pick yet.
        if self.packing.running() || self.rereading() {
            return;
        }
        let Some(archive) = self.archive.borrow().clone() else {
            return;
        };
        if self.wait_for_drop() {
            return;
        }
        if asks_for_destination(
            self.mode.get(),
            self.output_chosen.get(),
            &self.settings.borrow(),
        ) {
            let gone = self
                .settings
                .borrow()
                .missing_folder()
                .map(Path::to_path_buf);
            if let Some(gone) = gone {
                let text = self
                    .ui()
                    .global::<Messages>()
                    .invoke_destination_missing(gone.display().to_string().into());
                self.notify(&text, true);
            }
            // The output follows the folder picked; Extract then runs there.
            self.pick_default_folder();
            return;
        }
        let keep = self.keeps_archive();
        // The first run that removes the archive says what happens if the
        // computer stops halfway, before anything is touched.
        if !self.safety_answered.replace(false)
            && shows_safety_note(self.mode.get(), keep, &self.settings.borrow())
        {
            self.ui().set_safety_shown(true);
            return;
        }
        self.runner.clear_queue();
        let ui = self.ui();
        let output = self.output.borrow().clone();
        let request = Request::Extract {
            archive,
            // A resume must go where it started; the journal knows where.
            // Only a folder picked in the dialog is the person's word.
            output: match self.mode.get() {
                Mode::Fresh if self.output_chosen.get() => Output::Named(output.clone()),
                Mode::Fresh => Output::Computed(output.clone()),
                _ => Output::Default,
            },
            keep_free: self.keep_free.get(),
            verify_first: ui.get_verify_first(),
            keep_archive: keep,
            password: self.password.borrow().clone(),
            merge: false,
            here: false,
            existing: self.settings.borrow().existing_files,
            only: None,
            nested: None,
            selected_parts: self.selected_parts(),
            skip_damaged: false,
            // A resume reads the names as its journal says.
            names: match self.mode.get() {
                Mode::Fresh => self.names.get(),
                _ => None,
            },
        };
        let mut task = Task::extract(&self.name.borrow(), Some(&output), keep);
        if self.mode.get() == Mode::Resume && self.selected_run.get() {
            task = task.selecting();
        }
        self.start_extraction(task, request);
    }

    fn safety_answered(&self, dont_show: bool) {
        self.ui().set_safety_shown(false);
        if dont_show {
            self.change_settings(|s| s.safety_note_shown = true);
        }
        self.safety_answered.set(true);
        self.extract();
        // A guard in extract may have returned before reading it.
        self.safety_answered.set(false);
    }

    fn start_extraction(&self, task: Task, request: Request) {
        if self.update_blocks_jobs() {
            return;
        }
        self.invalidate_preview_cache();
        self.runner.clear_queue();
        // A new run may open the folder once more.
        self.folder_opened.set(false);
        // On Windows our read handle would block the exclusive one the
        // extraction takes, so the worker closes it first, waiting out any
        // plan still being worked out. A compressed tar was decoded whole to
        // list it; what that measured goes on to the run, which would
        // otherwise decode it all again under "Checking disk space".
        let job = self.job.replace(SharedJob::default());
        self.runner.start_after(
            move |counters| {
                let scan = job
                    .lock()
                    .ok()
                    .and_then(|mut j| j.take())
                    .and_then(|j| j.storage.reads().scanned());
                counters.reading.keep_scan(scan);
            },
            task,
            request,
        );
    }

    /// Asks where the rows chosen in the tree go, starting where the whole
    /// archive would, then extracts only those, keeping the archive
    /// whatever "Remove the archive during extraction" says.
    fn extract_selected(&self) {
        if self.runner.running() || self.packing.running() || self.mode.get() != Mode::Fresh {
            return;
        }
        let chosen = match self.entries.borrow().as_ref() {
            Some(tree) => tree.chosen(),
            None => return,
        };
        if chosen.is_empty() {
            return;
        }
        let Some(archive) = self.archive.borrow().clone() else {
            return;
        };
        // Mid re-read, the pick is not yet what the chosen rows are in.
        if self.rereading() {
            return;
        }
        let only = Only {
            paths: chosen.into_iter().map(PathBuf::from).collect(),
            names: self.names.get(),
            shown: self.shown_names.get(),
        };
        if let Some(answer) = PICKED.with(|p| p.borrow().as_ref().map(|f| f())) {
            if let Some(dir) = answer {
                self.extract_only(&archive, only, dir);
            }
            return;
        }
        let ui = self.ui();
        let output = self.output.borrow().clone();
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_title(ui.global::<Messages>().invoke_destination_title().as_str())
            .set_parent(&ui.window().window_handle());
        // The destination itself may not exist yet; its parent does.
        if let Some(dir) = output.parent() {
            dialog = dialog.set_directory(dir);
        }
        let _ = slint::spawn_local(async move {
            if let Some(dir) = dialog.pick_folder().await {
                with_app(|app| app.extract_only(&archive, only, dir.path().to_path_buf()));
            }
        });
    }

    /// `archive` is the one open when the folder was asked for: the picker
    /// may not block the window, and the paths belong to that archive, read
    /// in the encoding the tree showed then.
    fn extract_only(&self, archive: &Path, only: Only, output: PathBuf) {
        if self.update_blocks_jobs() {
            return;
        }
        if self.runner.running()
            || self.mode.get() != Mode::Fresh
            || self.archive.borrow().as_deref() != Some(archive)
            || self.shown_names.get() != only.shown
            || self.rereading()
            || self.wait_for_drop()
        {
            return;
        }
        let request = Request::Extract {
            archive: archive.to_path_buf(),
            output: Output::Named(output.clone()),
            keep_free: self.keep_free.get(),
            verify_first: self.ui().get_verify_first(),
            keep_archive: true,
            password: self.password.borrow().clone(),
            merge: false,
            here: false,
            existing: self.settings.borrow().existing_files,
            only: Some(only.paths),
            nested: None,
            selected_parts: self.selected_parts(),
            skip_damaged: false,
            names: only.names,
        };
        let task = Task::extract(&self.name.borrow(), Some(&output), true).selecting();
        self.start_extraction(task, request);
    }

    fn can_open_entry(&self) -> bool {
        let ui = self.ui();
        ui.get_screen() == Screen::Opened
            && self.mode.get() == Mode::Fresh
            && ui.get_task().phase == Phase::Idle
            && !ui.get_relocated_parts()
            && !self.rereading()
            && !ui.get_open_entry_preparing()
            && !self.runner.running()
            && !self.packing.running()
    }

    fn open_entry(&self, row: i32) {
        if !self.can_open_entry() || self.wait_for_drop() {
            return;
        }
        let Some(plan) = usize::try_from(row)
            .ok()
            .and_then(|row| self.entries.borrow().as_ref()?.open_plan(row))
        else {
            return;
        };
        let Some(archive) = self.archive.borrow().clone() else {
            return;
        };
        let source = drag::Source {
            archive,
            password: self.password.borrow().clone(),
            keep_free: self.keep_free.get(),
            names: self.names.get(),
        };
        let cached = self
            .open_copies
            .borrow()
            .iter()
            .find(|(open, _)| *open == plan)
            .map(|(_, open)| open.copy.clone());
        let stop = self.stop_preview.clone();
        let launcher = TEST_OPENER.with(|test| test.borrow_mut().take());
        self.ui().set_open_entry_preparing(true);
        std::thread::spawn(move || {
            let staged: Result<Arc<open_entry::Staged>> = (|| {
                let staged = match cached {
                    Some(copy) if copy.can_reuse() => copy,
                    _ => Arc::new(open_entry::stage(&source, &plan, &stop)?),
                };
                if stop.load(Ordering::Acquire) {
                    anyhow::bail!("the temporary extraction stopped");
                }
                match launcher {
                    Some(open) => open(staged.path())?,
                    None => platform::open_preview(staged.path())?,
                }
                Ok(staged)
            })();
            if stop.load(Ordering::Acquire) {
                return;
            }
            post(move |app| {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let ui = app.ui();
                ui.set_open_entry_preparing(false);
                match staged {
                    Ok(staged) => app.keep_open_copy(plan, staged),
                    Err(error)
                        if error.is::<hatchzip_core::archive::PasswordNeeded>()
                            || error.is::<hatchzip_core::archive::WrongPassword>() => {}
                    Err(error) => {
                        let text = ui.global::<Messages>().invoke_open_entry_failed();
                        eprintln!("could not open an archive entry: {error:#}");
                        app.notify(&text, true);
                    }
                }
            });
        });
    }

    /// Notes `copy` as the newest for `plan`, and moves the copies that
    /// leave the cache to the retained ones.
    fn keep_open_copy(&self, plan: open_entry::Plan, copy: Arc<open_entry::Staged>) {
        let out = open_entry::keep_open(
            &mut self.open_copies.borrow_mut(),
            plan,
            copy,
            Instant::now(),
        );
        self.retained_copies.borrow_mut().extend(out);
        self.prune_retained_copies();
    }

    fn invalidate_preview_cache(&self) {
        self.retained_copies.borrow_mut().extend(
            self.open_copies
                .borrow_mut()
                .drain(..)
                .map(|(_, open)| open),
        );
        self.prune_retained_copies();
    }

    fn prune_retained_copies(&self) {
        let mut retained = self.retained_copies.borrow_mut();
        // Oldest first, whichever list a copy came from.
        retained.sort_by_key(|open| open.at);
        let now = Instant::now();
        open_entry::prune_retained(
            &mut retained,
            |open| open.copy.len(),
            |open| open.try_remove(now),
        );
    }

    fn close_previews(&self) {
        self.stop_preview.store(true, Ordering::Release);
        if self.ui().get_password_shown() {
            self.ui().invoke_password_cancel();
        }
        self.open_copies.borrow_mut().clear();
        self.retained_copies.borrow_mut().clear();
    }

    /// Entries dragged out are still being extracted from the archive, which
    /// a run must not change or journal under them: says so and returns true.
    fn wait_for_drop(&self) -> bool {
        if self.ui().get_open_entry_preparing() {
            let text = self.ui().global::<Messages>().invoke_open_entry_preparing();
            self.notify(&text, false);
            return true;
        }
        if !drag::busy() {
            return false;
        }
        let text = self.ui().global::<Messages>().invoke_drag_busy();
        self.notify(&text, true);
        true
    }

    fn transfer(&self, row: i32, keyboard: bool) -> Option<(Drag, u64, bool)> {
        if !self.can_open_entry() {
            return None;
        }
        let row = usize::try_from(row).ok()?;
        let entries = self.entries.borrow();
        let tree = entries.as_ref()?;
        let (paths, size, chosen) = if keyboard {
            tree.copied(row)
        } else {
            tree.dragged(row)
        }?;
        if paths.is_empty() {
            return None;
        }
        let drag = Drag {
            source: drag::Source {
                archive: self.archive.borrow().clone()?,
                password: self.password.borrow().clone(),
                keep_free: self.keep_free.get(),
                names: self.names.get(),
            },
            entries: paths
                .into_iter()
                .map(|(path, dir)| Dragged {
                    path: PathBuf::from(path),
                    dir,
                })
                .collect(),
        };
        Some((drag, size, chosen))
    }

    fn copy_entries(&self, row: i32, keyboard: bool) {
        let Some((drag, _, _)) = self.transfer(row, keyboard) else {
            return;
        };
        if self.wait_for_drop() {
            return;
        }
        let stop = self.stop_preview.clone();
        self.ui().set_open_entry_preparing(true);
        // Opening and planning can take a long time before the engine sees
        // stop. The worker owns its folder, so closing never waits for it.
        std::thread::spawn(move || {
            let result = drag.for_clipboard(&stop);
            if stop.load(Ordering::Acquire) {
                return;
            }
            post(move |app| {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let ui = app.ui();
                ui.set_open_entry_preparing(false);
                let copied = result.and_then(|files| {
                    let published = if let Some(watch) = CLIPBOARD.take() {
                        watch(&files.paths)
                    } else {
                        platform::copy_files(ui.window(), &files.paths)
                    };
                    // Removing a large tree can also block the event loop.
                    let obsolete = if published.is_ok() {
                        app.clipboard.replace(Some(files))
                    } else {
                        Some(files)
                    };
                    if let Some(old) = obsolete {
                        std::thread::spawn(move || drop(old));
                    }
                    published
                });
                let messages = ui.global::<Messages>();
                match copied {
                    Ok(()) => app.notify(&messages.invoke_copy_ready(), false),
                    Err(error) if error.is::<platform::ClipboardFocusLost>() => {
                        app.notify(&messages.invoke_copy_focus_lost(), true);
                    }
                    Err(error) if error.is::<drag::NoSpace>() => drag_failed(error),
                    Err(error) => {
                        eprintln!("could not copy archive entries: {error:#}");
                        app.notify(&messages.invoke_copy_failed(), true);
                    }
                }
            });
        });
    }

    /// The press on `row` moved far enough to be a drag: hands the rows it
    /// takes to the system, to drop in a folder. Only for an archive nothing
    /// was extracted from yet, while nothing runs, like "Extract selected…".
    fn drag_out(&self, row: i32) {
        if !platform::DRAG_OUT && DRAGGED.with(|d| d.borrow().is_none()) {
            return;
        }
        let Some((drag, size, chosen)) = self.transfer(row, false) else {
            return;
        };
        let ui = self.ui();
        if let Some(limit) = platform::DRAG_LIMIT
            && size > limit
        {
            let text = ui
                .global::<Messages>()
                .invoke_drag_too_large(human(limit).into());
            self.notify(&text, true);
            return;
        }
        ui.set_drag_chosen(chosen);
        ui.set_drag_row(row);
        let watched = DRAGGED.with(|d| match d.borrow().as_ref() {
            Some(watch) => {
                watch(
                    drag.entries
                        .iter()
                        .map(|e| e.path.to_string_lossy().into_owned())
                        .collect(),
                );
                true
            }
            None => false,
        });
        if watched {
            drag_ended();
            return;
        }
        if !platform::drag_out(ui.window(), drag) {
            drag_ended();
        }
    }

    /// Queues the archives this run left in the output, each into its own
    /// folder next to it. Only the files the run wrote are considered, so a
    /// file that was already there is never extracted as if it were new.
    fn extract_inside(&self) {
        if self.update_blocks_jobs() {
            return;
        }
        let (nested, written) = self
            .runner
            .task
            .borrow()
            .as_ref()
            .map(|t| (t.nested.clone(), t.written.clone()))
            .unwrap_or_default();
        if self.packing.running() {
            return;
        }
        let nested: Vec<PathBuf> = nested
            .into_iter()
            .filter(|p| hatchzip_core::archive::nested_kind(p).is_some())
            .collect();
        if nested.is_empty() {
            return;
        }
        let keep = self
            .runner
            .task
            .borrow()
            .as_ref()
            .map(Task::keeps_archive)
            .unwrap_or_else(|| self.keeps_archive());
        let keep_free = self
            .runner
            .keep_free()
            .unwrap_or_else(|| self.keep_free.get());
        let verify_first = self.ui().get_verify_first();
        let password = self.password.borrow().clone();
        let jobs = nested
            .iter()
            .map(|path| {
                let (task, mut request) = crate::task_window::nested_job(
                    path,
                    written.clone(),
                    keep,
                    keep_free,
                    verify_first,
                );
                if let Some(p) = &password {
                    request.set_password(p.clone());
                }
                (task, request)
            })
            .collect();
        self.runner.start_queue(jobs);
    }

    /// Stops a half-done extraction for good and makes the archive whole.
    fn give_back(&self) {
        if self.update_blocks_jobs() {
            return;
        }
        if self.runner.running() || self.packing.running() {
            return;
        }
        let Some(archive) = self
            .runner
            .archive()
            .or_else(|| self.archive.borrow().clone())
        else {
            return;
        };
        let name = self
            .runner
            .task
            .borrow()
            .as_ref()
            .map_or_else(|| self.name.borrow().clone(), |t| t.name().to_string());
        let password = self.runner.password();
        self.runner.clear_queue();
        // Restore writes to the archive, so our read handle goes first, as
        // for an extraction.
        let job = self.job.replace(SharedJob::default());
        self.runner.start_after(
            move |_| drop(job.lock().map(|mut j| j.take())),
            Task::restore(&name),
            Request::Restore { archive, password },
        );
    }

    fn test(&self) {
        if self.update_blocks_jobs() {
            return;
        }
        // Nor while the names are being read again: a test reads them as
        // the tree shows them, and the tree doesn't show the pick yet.
        if self.packing.running() || self.rereading() || self.ui().get_open_entry_preparing() {
            return;
        }
        let Some(archive) = self.archive.borrow().clone() else {
            return;
        };
        self.runner.clear_queue();
        if !self.picked_parts.borrow().is_empty() {
            let request = Request::TestParts {
                archive,
                selected: self.picked_parts.borrow().clone(),
                password: self.password.borrow().clone(),
                // Picked parts are tested only on a fresh set.
                names: self.names.get(),
            };
            self.runner.start(Task::test(&self.name.borrow()), request);
            return;
        }
        let request = Request::Test {
            archive,
            password: self.password.borrow().clone(),
            // A half-extracted archive is refused for testing, and says so,
            // whatever was picked.
            names: match self.mode.get() {
                Mode::Fresh => self.names.get(),
                _ => None,
            },
        };
        self.runner.start(Task::test(&self.name.borrow()), request);
    }

    fn selected_parts(&self) -> Vec<PathBuf> {
        self.picked_parts.borrow().clone()
    }

    fn back(&self) {
        self.runner.clear_queue();
        let was_test = self
            .runner
            .task
            .borrow()
            .as_ref()
            .is_some_and(|t| t.view.is_test);
        // A test only reads, so the archive is as it was.
        if was_test {
            *self.runner.task.borrow_mut() = None;
            show_task(&self.ui(), TaskView::default());
            // The language may have changed while the test was on screen.
            self.refresh_plan();
            return;
        }
        // Anything else may have changed the archive: look again. The path
        // is copied out first, since opening replaces it.
        let path = self
            .runner
            .archive()
            .or_else(|| self.archive.borrow().clone());
        if let Some(path) = path {
            // The archive still there after a run of its own, such as one
            // that kept it or found no room, keeps the encoding picked for
            // it. One with a journal reads the names as the journal says,
            // and a pick that differs would only be refused.
            let journaled = session::locate(&path).is_ok_and(|(_, paths)| paths.exists());
            // The pick the tree shows, not one still being read.
            let names = self.shown_pick.get().filter(|_| {
                self.archive.borrow().as_ref() == Some(&path) && path.is_file() && !journaled
            });
            self.open_with(path, names);
        }
    }

    /// The run's output, not the last nested archive's folder. The "After
    /// extracting" setting opens this once per run.
    fn open_folder(&self) {
        let task = self.runner.task.borrow();
        if let Some(out) = task.as_ref().and_then(|t| t.output.clone()) {
            open_folder_or_parent(&out);
        }
    }

    fn startup_notices(&self, had_settings: bool, source_date: Option<u64>, now: u64) {
        let s = self.settings.borrow().clone();
        let start = updates::start(s.last_version.as_deref(), had_settings, updates::VERSION);
        if updates::should_save(s.last_version.as_deref(), updates::VERSION) {
            self.change_settings(|s| s.last_version = Some(updates::VERSION.to_string()));
        }
        if start == updates::Start::Upgraded && s.whats_new && !updates::highlights().is_empty() {
            self.show_whats_new();
        }
        // The reminder lives on the start screen. Started with an archive,
        // the window never shows it, so it isn't counted as shown either.
        // With update checks on, the app hears of a new version within a
        // day, so the reminder that this one is old would only repeat it.
        if s.old_version_reminder
            && !(s.check_updates == Some(true) && has_updater())
            && self.ui().get_screen() == Screen::Empty
            && !platform::update_channel().updates_itself()
            && let Some(months) = updates::old_version_months(source_date, s.old_version_shown, now)
        {
            self.change_settings(|s| s.old_version_shown = Some(now));
            self.show_old_version(Some(months));
        }
    }

    /// The start screen's reminder, `None` to hide it.
    fn show_old_version(&self, months: Option<u64>) {
        self.old_version_months.set(months);
        let ui = self.ui();
        let text = months.map_or_else(Default::default, |n| {
            let n = i32::try_from(n).unwrap_or(i32::MAX);
            ui.global::<Messages>().invoke_old_version(n)
        });
        ui.set_old_version_text(text);
    }

    /// A package manager's install shows its command; anything else opens
    /// the download, or the Store page, in the browser. The app itself never
    /// connects to the network.
    fn check_for_updates(&self) {
        // The person turned checks on: ask the helper now, whatever the day.
        if self.settings.borrow().check_updates == Some(true) && has_updater() {
            self.check_for_update(true, updates::now());
            return;
        }
        let platform::Channel::Manager { name, command, .. } = platform::update_channel() else {
            let _ = open::that_detached(platform::update_url());
            return;
        };
        let mut window = self.update_command.borrow_mut();
        if window.is_none() {
            let Ok(w) = UpdateCommandWindow::new() else {
                return;
            };
            self.style_window(w.global::<Theme>(), w.global::<Palette>());
            let weak = w.as_weak();
            w.on_dismiss(move || {
                if let Some(w) = weak.upgrade() {
                    let _ = w.hide();
                }
            });
            *window = Some(w);
        }
        if let Some(w) = window.as_ref() {
            w.set_manager(name.into());
            w.set_command(command.into());
            let _ = w.show();
        }
    }

    fn show_whats_new(&self) {
        let mut window = self.whats_new.borrow_mut();
        if window.is_none() {
            let Ok(w) = WhatsNewWindow::new() else { return };
            self.style_window(w.global::<Theme>(), w.global::<Palette>());
            w.set_version(updates::VERSION.into());
            let lines: Vec<slint::SharedString> =
                updates::highlights().into_iter().map(Into::into).collect();
            w.set_highlights(ModelRc::new(slint::VecModel::from(lines)));
            w.on_release_notes(|| {
                let _ = open::that_detached(updates::release_notes_url());
            });
            let weak = w.as_weak();
            w.on_dismiss(move || {
                if let Some(w) = weak.upgrade() {
                    let _ = w.hide();
                }
            });
            *window = Some(w);
        }
        if let Some(w) = window.as_ref() {
            let _ = w.show();
        }
    }

    fn start_update_checks(&self, now: u64) {
        let Some((helper, inline)) = helper() else {
            return;
        };
        let last = helper.clone();
        background(
            inline,
            move || updater::last_result(&*last),
            |result| with_app(|app| app.show_last_result(result)),
        );
        let answer = self.settings.borrow().check_updates;
        match answer {
            None => self.ask_about_updates(),
            Some(true) => self.check_for_update(false, now),
            Some(false) => {}
        }
        // The app may stay open for days; a check that was due during a
        // job, or the next day's, happens within the hour.
        if !inline {
            self.update_timer.start(
                slint::TimerMode::Repeated,
                Duration::from_secs(60 * 60),
                || with_app(|app| app.check_for_update(false, updates::now())),
            );
        }
    }

    /// An extraction or a pack runs in this window. The helper itself
    /// refuses while another HatchZip program runs.
    fn jobs_running(&self) -> bool {
        FAKE_JOB.with(Cell::get) || self.runner.running() || self.packing.running()
    }

    fn ask_about_updates(&self) {
        let mut window = self.update_ask.borrow_mut();
        if window.is_none() {
            let Ok(w) = UpdateAskWindow::new() else {
                return;
            };
            self.style_window(w.global::<Theme>(), w.global::<Palette>());
            let weak = w.as_weak();
            w.on_answer(move |yes| {
                if let Some(w) = weak.upgrade() {
                    let _ = w.hide();
                }
                with_app(|app| app.set_check_updates(yes));
            });
            // Closed without an answer is no, so it isn't asked every start.
            w.window().on_close_requested(|| {
                with_app(|app| app.set_check_updates(false));
                slint::CloseRequestResponse::HideWindow
            });
            *window = Some(w);
        }
        if let Some(w) = window.as_ref() {
            let _ = w.show();
        }
    }

    fn set_check_updates(&self, on: bool) {
        self.change_settings(|s| s.check_updates = Some(on));
        if on {
            self.show_old_version(None);
        }
        self.show_choices();
        if on {
            self.check_for_update(false, updates::now());
        }
    }

    /// Asks the helper for the latest release: when checks are on and one
    /// is due, never while a job runs, or `manual`ly from the Help menu.
    fn check_for_update(&self, manual: bool, now: u64) {
        let (seen, due) = {
            let s = self.settings.borrow();
            let due = s.check_updates == Some(true) && updater::due(s.update_checked, now);
            (s.update_seen, due)
        };
        if self.update_busy.get() {
            // A check or a download is under way; a manual check gets that
            // check's answer, and a download shows itself.
            if manual {
                self.update_manual_pending.set(true);
                self.raise_update_window();
            }
            return;
        }
        if !manual && (!due || self.jobs_running()) {
            return;
        }
        let Some((helper, inline)) = helper() else {
            return;
        };
        self.update_busy.set(true);
        let asset = platform::update_asset();
        background(
            inline,
            move || updater::check(&*helper, seen, asset.as_deref()),
            move |check| with_app(|app| app.checked(check, manual, now)),
        );
    }

    fn checked(&self, check: updater::Check, manual: bool, now: u64) {
        self.update_busy.set(false);
        let manual = manual || self.update_manual_pending.replace(false);
        match check {
            updater::Check::Update(release) => {
                self.change_settings(|s| {
                    s.update_checked = Some(now);
                    s.update_seen = Some(release.published);
                });
                let skipped = self.settings.borrow().skipped_version.as_deref()
                    == Some(release.version.as_str());
                if manual || !skipped {
                    self.present(UpdateShown::Offer(release));
                }
            }
            updater::Check::Current { published } => {
                self.change_settings(|s| {
                    s.update_checked = Some(now);
                    s.update_seen = Some(published);
                });
                if manual {
                    let title = self.ui().global::<Messages>().invoke_update_up_to_date();
                    self.present(UpdateShown::Message(title, Default::default()));
                }
            }
            updater::Check::Disabled => {
                if manual {
                    let _ = open::that_detached(platform::update_url());
                }
            }
            updater::Check::Failed(reason) => {
                // Once a day even when it fails, so a lasting problem (no
                // network, a refused feed) isn't retried every hour.
                self.change_settings(|s| s.update_checked = Some(now));
                eprintln!("hatchzip-gui: checking for updates: {reason}");
                if manual {
                    let ui = self.ui();
                    let m = ui.global::<Messages>();
                    self.present(UpdateShown::Message(
                        m.invoke_check_for_updates(),
                        m.invoke_update_check_failed(reason.into()),
                    ));
                }
            }
        }
    }

    fn update_window(&self) -> Option<UpdateWindow> {
        let mut window = self.update_window.borrow_mut();
        if window.is_none() {
            let w = UpdateWindow::new().ok()?;
            w.set_installed_version(updates::VERSION.into());
            self.style_window(w.global::<Theme>(), w.global::<Palette>());
            w.on_update_now(|| with_app(|app| app.update_now()));
            let weak = w.as_weak();
            w.on_later(move || {
                if let Some(w) = weak.upgrade() {
                    let _ = w.hide();
                }
                with_app(|app| app.show_next_update());
            });
            let weak = w.as_weak();
            w.on_skip(move || {
                if let Some(w) = weak.upgrade() {
                    let _ = w.hide();
                    let version = w.get_version().to_string();
                    with_app(|app| {
                        app.change_settings(|s| s.skipped_version = Some(version));
                        app.show_next_update();
                    });
                }
            });
            // Closed during a download, the window stays the download's: what
            // waits shows once the download has ended.
            w.window().on_close_requested(|| {
                with_app(|app| app.show_next_update());
                slint::CloseRequestResponse::HideWindow
            });
            *window = Some(w);
        }
        window.as_ref().map(|w| w.clone_strong())
    }

    fn show_update(&self, release: updater::Release) {
        let Some(w) = self.update_window() else {
            return;
        };
        w.set_message_only(false);
        w.set_version(release.version.clone().into());
        w.set_notes(updater::plain_notes(&release.notes).into());
        w.set_status(Default::default());
        w.set_working(false);
        w.set_installs(release.asset.as_deref().is_some_and(installs_here));
        *self.update_release.borrow_mut() = Some(release);
        let _ = w.show();
    }

    fn show_update_message(&self, title: slint::SharedString, text: slint::SharedString) {
        let Some(w) = self.update_window() else {
            return;
        };
        w.set_message_only(true);
        w.set_message_title(title);
        w.set_notes(Default::default());
        w.set_status(text);
        w.set_working(false);
        let _ = w.show();
    }

    fn show_last_result(&self, result: Option<updater::LastResult>) {
        let ui = self.ui();
        let m = ui.global::<Messages>();
        let (version, text) = match result {
            None | Some(updater::LastResult::Installed) => return,
            Some(updater::LastResult::Busy { version, programs }) => {
                (version, m.invoke_update_busy(programs.join(", ").into()))
            }
            Some(updater::LastResult::Failed { version, message }) => {
                (version, m.invoke_update_failed(message.into()))
            }
            Some(updater::LastResult::Running { version }) => {
                (version, m.invoke_update_still_running())
            }
        };
        self.present(UpdateShown::Message(
            m.invoke_update_unfinished(version.into()),
            text,
        ));
    }

    /// Shows it now, or once the window is free and, for an offer, no job
    /// runs: an offer never appears in the middle of an extraction.
    fn present(&self, shown: UpdateShown) {
        let window_busy = self
            .update_window
            .borrow()
            .as_ref()
            .is_some_and(|w| w.window().is_visible() || w.get_working());
        let held = matches!(shown, UpdateShown::Offer(_)) && self.jobs_running();
        if window_busy || held {
            self.update_queue.borrow_mut().push_back(shown);
            if held && !self.update_hold_timer.running() {
                self.update_hold_timer.start(
                    slint::TimerMode::Repeated,
                    Duration::from_secs(30),
                    || with_app(|app| app.show_next_update()),
                );
            }
            return;
        }
        match shown {
            UpdateShown::Offer(release) => self.show_update(release),
            UpdateShown::Message(title, text) => self.show_update_message(title, text),
        }
    }

    /// The next thing waiting for the update window, if it can show now.
    fn show_next_update(&self) {
        if self
            .update_window
            .borrow()
            .as_ref()
            .is_some_and(|w| w.window().is_visible() || w.get_working())
        {
            return;
        }
        let next = {
            let mut queue = self.update_queue.borrow_mut();
            let offer_waits =
                matches!(queue.front(), Some(UpdateShown::Offer(_))) && self.jobs_running();
            if offer_waits { None } else { queue.pop_front() }
        };
        match next {
            Some(UpdateShown::Offer(release)) => self.show_update(release),
            Some(UpdateShown::Message(title, text)) => self.show_update_message(title, text),
            None => {}
        }
        if self.update_queue.borrow().is_empty() {
            self.update_hold_timer.stop();
        }
    }

    /// While an update downloads, nothing may start that quitting would
    /// interrupt. Brings the download to the front instead and says no.
    fn update_blocks_jobs(&self) -> bool {
        if !self.update_installing.get() {
            return false;
        }
        self.raise_update_window();
        true
    }

    fn raise_update_window(&self) {
        if let Some(w) = self.update_window.borrow().as_ref()
            && w.get_working()
        {
            let _ = w.show();
        }
    }

    /// Update now: the helper downloads and checks the update while the
    /// app is open, then the app quits and the helper installs it and
    /// opens the app again. Refused while a job runs here, since quitting
    /// would interrupt it.
    fn update_now(&self) {
        let Some(w) = self
            .update_window
            .borrow()
            .as_ref()
            .map(|w| w.clone_strong())
        else {
            return;
        };
        let release = self.update_release.borrow().clone();
        let (Some(release), true) = (release, w.get_installs()) else {
            let _ = open::that_detached(platform::update_url());
            let _ = w.hide();
            return;
        };
        let ui = self.ui();
        let m = ui.global::<Messages>();
        if self.jobs_running() {
            w.set_status(m.invoke_update_job_running());
            return;
        }
        let (Some((helper, inline)), Some(asset), Ok(relaunch)) =
            (helper(), release.asset.clone(), relaunch_target())
        else {
            let _ = open::that_detached(platform::update_url());
            return;
        };
        if self.update_busy.get() {
            return;
        }
        self.update_busy.set(true);
        self.update_installing.set(true);
        w.set_working(true);
        w.set_status(m.invoke_update_downloading(0));
        let seen = self.settings.borrow().update_seen;
        let progress = move |done: u64, total: u64| {
            let percent = i32::try_from(done * 100 / total.max(1)).unwrap_or(100);
            let show = move || {
                with_app(|app| {
                    if let Some(w) = app.update_window.borrow().as_ref() {
                        let ui = app.ui();
                        let m = ui.global::<Messages>();
                        w.set_status(m.invoke_update_downloading(percent));
                    }
                });
            };
            if inline {
                show();
            } else {
                let _ = slint::invoke_from_event_loop(show);
            }
        };
        background(
            inline,
            move || updater::install(&*helper, &release, &asset, seen, &relaunch, progress),
            |end| with_app(|app| app.installed(end)),
        );
    }

    fn installed(&self, end: updater::Install) {
        self.update_busy.set(false);
        self.update_installing.set(false);
        // A manual check asked for during the download has had its answer.
        self.update_manual_pending.set(false);
        let Some(w) = self
            .update_window
            .borrow()
            .as_ref()
            .map(|w| w.clone_strong())
        else {
            return;
        };
        w.set_working(false);
        let ui = self.ui();
        let m = ui.global::<Messages>();
        match end {
            updater::Install::Ready => {
                // Once more: quitting now would interrupt a job, and the
                // helper gives up by itself when the app doesn't quit.
                if self.jobs_running() {
                    let _ = w.show();
                    w.set_status(m.invoke_update_job_running());
                    return;
                }
                // The helper installs once this process is gone.
                let _ = w.hide();
                self.close_previews();
                let _ = slint::quit_event_loop();
                return;
            }
            updater::Install::Busy(programs) => {
                w.set_status(m.invoke_update_busy(programs.join(", ").into()));
            }
            updater::Install::Disabled => {
                w.set_installs(false);
                w.set_status(Default::default());
            }
            updater::Install::Failed(reason) => {
                // Update now becomes Download, so the person can still get it.
                w.set_installs(false);
                w.set_status(m.invoke_update_failed(reason.into()));
            }
        }
        // Closed during the download, it comes back with how it ended.
        let _ = w.show();
    }

    /// The language's font and the chosen appearance, for a window opened
    /// after the main one.
    fn style_window(&self, theme: Theme<'_>, palette: Palette<'_>) {
        locale::style(theme);
        let appearance = self.settings.borrow().appearance;
        if appearance != Appearance::System {
            palette.set_color_scheme(sw::color_scheme(appearance));
        }
    }

    fn show_about(&self) {
        let mut about = self.about.borrow_mut();
        if about.is_none() {
            let Ok(w) = AboutWindow::new() else { return };
            locale::style(w.global::<Theme>());
            let appearance = self.settings.borrow().appearance;
            if appearance != Appearance::System {
                w.global::<Palette>()
                    .set_color_scheme(sw::color_scheme(appearance));
            }
            w.set_version(env!("CARGO_PKG_VERSION").into());
            w.on_open_link(|| {
                let _ = open::that_detached(REPO);
            });
            let weak = w.as_weak();
            w.on_dismiss(move || {
                if let Some(w) = weak.upgrade() {
                    let _ = w.hide();
                }
            });
            *about = Some(w);
        }
        if let Some(w) = about.as_ref() {
            let _ = w.show();
        }
    }
}

/// Each control of the Settings window calls the app, found through
/// [`with_app`] so the window doesn't keep it alive.
fn wire_settings(w: &SettingsWindow) {
    w.on_choose_language(|i| with_app(|app| app.choose_language(sw::language_code(i))));
    w.on_choose_appearance(|i| with_app(|app| app.choose_appearance(sw::appearance(i))));
    w.on_choose_after(|i| {
        with_app(|app| {
            app.change_settings(|s| s.after_extracting = sw::after_extracting(i));
            app.show_choices();
        })
    });
    let weak = w.as_weak();
    w.on_reduce_motion_toggled(move || {
        let on = weak.upgrade().is_some_and(|w| w.get_reduce_motion());
        with_app(|app| {
            app.change_settings(|s| s.reduce_motion = on);
            app.ui().global::<Theme>().set_user_reduce_motion(on);
            app.show_choices();
        });
    });
    let weak = w.as_weak();
    w.on_remember_runs_toggled(move || {
        let on = weak.upgrade().is_some_and(|w| w.get_remember_runs());
        with_app(|app| {
            app.change_settings(|s| {
                s.remember_runs = on;
                if !on {
                    s.recent.clear();
                }
            });
            app.show_recent();
            app.show_choices();
        });
    });
    let weak = w.as_weak();
    w.on_close_when_done_toggled(move || {
        let on = weak.upgrade().is_some_and(|w| w.get_close_when_done());
        with_app(|app| {
            app.change_settings(|s| s.close_when_done = on);
            app.show_choices();
        });
    });
    let weak = w.as_weak();
    w.on_support_line_toggled(move || {
        let on = weak.upgrade().is_some_and(|w| w.get_support_line());
        with_app(|app| {
            app.change_settings(|s| s.support_line = on);
            app.show_choices();
        });
    });
    let weak = w.as_weak();
    w.on_whats_new_toggled(move || {
        let on = weak.upgrade().is_some_and(|w| w.get_whats_new());
        with_app(|app| {
            app.change_settings(|s| s.whats_new = on);
            app.show_choices();
        });
    });
    let weak = w.as_weak();
    w.on_check_updates_toggled(move || {
        let on = weak.upgrade().is_some_and(|w| w.get_check_updates());
        with_app(|app| app.set_check_updates(on));
    });
    let weak = w.as_weak();
    w.on_old_version_reminder_toggled(move || {
        let on = weak.upgrade().is_some_and(|w| w.get_old_version_reminder());
        with_app(|app| {
            app.change_settings(|s| s.old_version_reminder = on);
            if !on {
                app.show_old_version(None);
            }
            app.show_choices();
        });
    });
    let weak = w.as_weak();
    w.on_remove_archive_toggled(move || {
        let keep = !weak.upgrade().is_some_and(|w| w.get_remove_archive());
        with_app(|app| app.set_keep_archive(keep));
    });
    let weak = w.as_weak();
    w.on_verify_first_toggled(move || {
        let on = weak.upgrade().is_some_and(|w| w.get_verify_first());
        with_app(|app| app.set_verify_first(on));
    });
    w.on_keep_free_edited(|text| with_app(|app| app.settings_keep_free_edited(&text)));
    w.on_choose_destination(|i| with_app(|app| app.choose_destination(sw::destination(i))));
    w.on_browse_destination(|| with_app(|app| app.pick_default_folder()));
    w.on_choose_existing(|i| {
        with_app(|app| {
            app.change_settings(|s| s.existing_files = sw::existing(i));
            app.show_choices();
        })
    });
    let weak = w.as_weak();
    w.on_shell_menu_toggled(move || {
        let on = weak.upgrade().is_some_and(|w| w.get_shell_menu_on());
        with_app(|app| app.shell_menu_toggled(on));
    });
    let weak = w.as_weak();
    w.on_saved_passwords_toggled(move || {
        let on = weak.upgrade().is_some_and(|w| w.get_saved_passwords());
        with_app(|app| app.saved_passwords_toggled(on));
    });
    w.on_add_password(|p| {
        with_app(|app| app.passwords(sw::PasswordAction::Add(p.to_string())));
    });
    w.on_remove_password(|p| {
        with_app(|app| app.passwords(sw::PasswordAction::Remove(p.to_string())));
    });
    w.on_clear_passwords(|| with_app(|app| app.passwords(sw::PasswordAction::Clear)));
    w.on_show_settings_file(|| with_app(|app| app.show_settings_file()));
    w.on_reset(|| with_app(|app| app.reset_settings()));
    let weak = w.as_weak();
    w.on_close_requested(move || {
        if let Some(w) = weak.upgrade() {
            let _ = w.hide();
        }
    });
}

/// Only a fresh extraction that removes the archive gets the note; a resume
/// has been through one already.
fn shows_safety_note(mode: Mode, keep: bool, settings: &Settings) -> bool {
    mode == Mode::Fresh && !keep && !settings.safety_note_shown
}

/// The site's section on what happens after a crash, in the language on
/// screen.
fn open_safety_page() {
    let page = if crate::locale::current()
        .to_ascii_lowercase()
        .starts_with("zh")
    {
        "https://hatchzip.dev/zh.html#crash"
    } else {
        "https://hatchzip.dev/#crash"
    };
    let _ = open::that_detached(page);
}

/// The sponsor page in the language on screen. Only a click opens it; the
/// line itself never touches the network.
pub fn open_sponsor_page() {
    let page = hatchzip_core::support::page(&crate::locale::current(), "app");
    let _ = open::that_detached(page);
}

/// Show the output or its closest surviving parent in the file manager.
/// Opening a directory as a document can launch an extracted app bundle.
pub(crate) fn open_folder_or_parent(folder: &Path) {
    let Some(target) = nearest_existing(folder) else {
        eprintln!(
            "hatchzip-gui: could not open {}: neither it nor any folder above it exists",
            folder.display()
        );
        return;
    };
    if let Err(e) = std::path::absolute(target).and_then(|p| platform::open_folder(&p)) {
        eprintln!("hatchzip-gui: could not open {}: {e}", target.display());
    }
}

/// `path` itself, or the closest ancestor of it that is a folder on disk.
fn nearest_existing(path: &Path) -> Option<&Path> {
    path.ancestors()
        .find(|p| !p.as_os_str().is_empty() && p.is_dir())
}

/// Shows `view` in the main window. File > Open has a property of its own:
/// bound to `task.phase`, Windows' native menu bar was rebuilt on every
/// progress tick, which made the whole window flash during a run (#123).
fn show_task(ui: &MainWindow, view: TaskView) {
    ui.set_can_open(matches!(
        view.phase,
        crate::Phase::Idle | crate::Phase::Done
    ));
    ui.set_task(view);
}

#[cfg(test)]
mod open_folder_tests {
    use super::nearest_existing;

    #[test]
    fn an_existing_folder_opens_itself() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(nearest_existing(dir.path()), Some(dir.path()));
    }

    #[test]
    fn a_removed_folder_falls_back_to_the_nearest_parent() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("out").join("nested");
        assert_eq!(nearest_existing(&gone), Some(dir.path()));
    }

    #[test]
    fn a_file_in_the_way_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(nearest_existing(&file.join("out")), Some(dir.path()));
    }

    #[test]
    fn a_relative_path_with_nothing_on_disk_finds_nothing() {
        let missing = std::path::Path::new("no-such-folder-hatchzip/out");
        assert_eq!(nearest_existing(missing), None);
    }
}

/// Whether Extract asks for the default folder again instead of starting:
/// a fresh archive the person did not send elsewhere, whose saved folder is
/// gone. Going next to the archive instead is not what they set up.
fn asks_for_destination(mode: Mode, output_chosen: bool, settings: &Settings) -> bool {
    mode == Mode::Fresh && !output_chosen && settings.missing_folder().is_some()
}

/// Some save dialogs (GTK, the portal) do not add the filter's extension to
/// a typed name. Keep the typed suffix when appending the chosen one.
fn archive_named(path: &Path, extension: &str) -> PathBuf {
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(extension))
    {
        return path.to_path_buf();
    }
    let mut named = path.as_os_str().to_owned();
    named.push(".");
    named.push(extension);
    PathBuf::from(named)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typed_name_gets_the_chosen_archive_extension_once() {
        assert_eq!(
            archive_named(Path::new("/a/site"), "7z"),
            Path::new("/a/site.7z")
        );
        assert_eq!(
            archive_named(Path::new("/a/site.7Z"), "7z"),
            Path::new("/a/site.7Z")
        );
        assert_eq!(
            archive_named(Path::new("/a/site"), "zip"),
            Path::new("/a/site.zip")
        );
        assert_eq!(
            archive_named(Path::new("/a/site.7z"), "zip"),
            Path::new("/a/site.7z.zip")
        );
        assert_eq!(
            archive_named(Path::new("/a/site.ZIP"), "zip"),
            Path::new("/a/site.ZIP")
        );
        assert_eq!(
            archive_named(Path::new("/a/site.zip"), "zip"),
            Path::new("/a/site.zip")
        );
    }

    #[test]
    fn a_removed_default_folder_asks_before_extracting() {
        let dir = tempfile::tempdir().unwrap();
        let s = Settings {
            destination: Destination::Folder,
            destination_folder: Some(dir.path().to_path_buf()),
            ..Settings::default()
        };
        assert!(!asks_for_destination(Mode::Fresh, false, &s));
        drop(dir);
        assert!(asks_for_destination(Mode::Fresh, false, &s));
        // A folder picked for this archive, or a resume, goes where it says.
        assert!(!asks_for_destination(Mode::Fresh, true, &s));
        assert!(!asks_for_destination(Mode::Resume, false, &s));
        // Nothing saved: next to the archive, as before.
        assert!(!asks_for_destination(
            Mode::Fresh,
            false,
            &Settings::default()
        ));
    }

    #[test]
    fn the_safety_note_comes_before_the_first_removing_run_only() {
        let fresh = Settings::default();
        assert!(shows_safety_note(Mode::Fresh, false, &fresh));
        // Keeping the archive, or resuming, deletes nothing new.
        assert!(!shows_safety_note(Mode::Fresh, true, &fresh));
        assert!(!shows_safety_note(Mode::Resume, false, &fresh));
        let seen = Settings {
            safety_note_shown: true,
            ..Settings::default()
        };
        assert!(!shows_safety_note(Mode::Fresh, false, &seen));
    }
}
