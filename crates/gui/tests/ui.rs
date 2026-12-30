//! Drives the real windows without a display, through Slint's testing
//! backend and its software renderer: open an archive by dropping it, watch
//! the space plan react, test it, extract it, type a password, give a half
//! extracted archive back, switch the right-click menu, and run a
//! right-click task, over existing files too.
//!
//! With `HATCHZIP_GUI_SHOTS=<dir>` every state is also saved as a PNG, in
//! light and dark, for checking the look by eye.
//!
//! The backend can be installed once per process, so this is one test.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use hatchzip_core::session::{self, State};
use hatchzip_gui::args::{TaskArgs, TaskKind};
use hatchzip_gui::backend::Drops;
use hatchzip_gui::settings::Settings;
use hatchzip_gui::{
    EntryRow, MainWindow, Mode, PackPhase, Palette, PasswordNotice, Phase, PlanView, Screen,
    TaskView, TaskWindow, main_window, task_window,
};
use i_slint_backend_testing::{ElementHandle, TestingBackend, TestingBackendOptions};
use i_slint_core::accessibility::AccessibleStringProperty;
use i_slint_core::item_tree::ParentItemTraversalMode;
use i_slint_core::window::WindowInner;
use slint::language::ColorScheme;
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalSize, Model, Timer, TimerMode};

const PASSWORD: &str = "open sesame";
/// The password of the archive that replaces one already open.
const OTHER_PASSWORD: &str = "close sesame";

fn make_zip(dir: &Path) -> PathBuf {
    make_zip_with(dir, None)
}

fn make_zip_with(dir: &Path, password: Option<&str>) -> PathBuf {
    let path = dir.join("northwind.zip");
    let mut w = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    let plain = zip::write::SimpleFileOptions::default();
    let opts = match password {
        Some(p) => plain.with_aes_encryption(zip::AesMode::Aes256, p),
        None => plain,
    };
    for d in ["Northwind/", "Northwind/bin/", "Northwind/data/"] {
        w.add_directory(d, plain).unwrap();
    }
    w.start_file("Northwind/README.txt", opts).unwrap();
    w.write_all(b"Northwind demo build.\n").unwrap();
    w.start_file("Northwind/bin/northwind", opts).unwrap();
    w.write_all(&vec![7u8; 300_000]).unwrap();
    for i in 0..30 {
        w.start_file(format!("Northwind/data/level{i:02}.pak"), opts)
            .unwrap();
        w.write_all(&vec![i as u8; 40_000 + i * 1000]).unwrap();
    }
    w.finish().unwrap();
    path
}

/// Runs the event loop until `done` holds, so worker threads can report in.
fn wait_until(what: &str, done: impl Fn() -> bool + 'static) {
    let ok = Rc::new(Cell::new(false));
    let start = Instant::now();
    let timer = Timer::default();
    let o = ok.clone();
    timer.start(TimerMode::Repeated, Duration::from_millis(5), move || {
        if done() {
            o.set(true);
            let _ = slint::quit_event_loop();
        } else if start.elapsed() > Duration::from_secs(30) {
            let _ = slint::quit_event_loop();
        }
    });
    // Hiding the last window also asks the loop to quit, so a stale quit can
    // end a run early; go round again until the condition or the deadline.
    while !ok.get() && start.elapsed() <= Duration::from_secs(30) {
        slint::run_event_loop().unwrap();
    }
    assert!(ok.get(), "timed out waiting for {what}");
}

fn shot(window: &slint::Window, name: &str) {
    let Some(dir) = std::env::var_os("HATCHZIP_GUI_SHOTS") else {
        return;
    };
    // Let state changes finish animating, as a person would see them.
    let start = Instant::now();
    wait_until("a moment", move || {
        start.elapsed() > Duration::from_millis(400)
    });
    let image = window.take_snapshot().expect("rendering a snapshot");
    let path = Path::new(&dir).join(format!("{name}.png"));
    let file = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    let mut png = png::Encoder::new(file, image.width(), image.height());
    png.set_color(png::ColorType::Rgba);
    png.set_depth(png::BitDepth::Eight);
    png.write_header()
        .unwrap()
        .write_image_data(image.as_bytes())
        .unwrap();
}

fn recovery_flow(scheme: ColorScheme, tag: &str) {
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("photos.zip");
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let stored =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file("album/good.txt", stored).unwrap();
    writer.write_all(b"complete file").unwrap();
    writer.start_file("last.txt", stored).unwrap();
    writer.write_all(b"last payload").unwrap();
    let mut bytes = writer.finish().unwrap().into_inner();
    let at = bytes
        .windows(12)
        .position(|w| w == b"last payload")
        .unwrap();
    let first = dir.path().join("photos (recovered)");
    fs::create_dir(&first).unwrap();
    fs::write(first.join("mine"), b"keep").unwrap();

    let drops = Drops::default();
    let ui = main_window::build(None, &drops, seen_safety_note(), None).unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(640.0, 440.0));
    bytes[at + 8] ^= 1;
    for (cut, number, reason) in [
        (true, 2, "last.txt ends before the file is complete."),
        (false, 3, "last.txt failed its checksum."),
    ] {
        let original = if cut { &bytes[..at + 5] } else { &bytes[..] };
        fs::write(&archive, original).unwrap();
        (drops.on_drop.borrow().as_ref().unwrap())(archive.clone());
        let w = ui.as_weak();
        wait_until("the damaged ZIP to open or fail", move || {
            let ui = w.unwrap();
            ui.get_screen() == Screen::Error
                || (ui.get_screen() == Screen::Opened && ui.get_plan().ready)
        });
        if cut {
            assert_eq!(ui.get_screen(), Screen::Error);
            assert!(ui.get_can_recover(), "{}", ui.get_error_text());
            shot(ui.window(), &format!("{tag}-recovery-offer"));
        } else {
            assert_eq!(ui.get_screen(), Screen::Opened);
            ui.invoke_test();
            let w = ui.as_weak();
            wait_until("the checksum failure", move || {
                w.unwrap().get_task().phase == Phase::Failed
            });
            assert!(ui.get_task().recoverable, "{}", ui.get_task().message);
        }
        click_control(&ui, "Recover what can be read");
        let w = ui.as_weak();
        wait_until("ZIP recovery", move || {
            matches!(w.unwrap().get_task().phase, Phase::Done | Phase::Failed)
        });
        assert_eq!(ui.get_screen(), Screen::Recovery);
        let task = ui.get_task();
        assert_eq!(task.phase, Phase::Done, "{}", task.reason);
        assert_eq!(
            task.message,
            "1 file recovered whole. The archive was not changed."
        );
        assert_eq!(task.damaged_summary, "1 entry skipped");
        assert_eq!(task.recovery_lines.row_count(), 1);
        assert_eq!(task.recovery_lines.row_data(0).unwrap().name, "last.txt");
        inside_window(&ui, reason);
        assert!(task.damaged_where.contains("hatchzip-damaged-entries.txt"));
        assert_eq!(task.damaged_where.contains("index"), cut);
        inside_window(&ui, "Open folder");
        let out = dir.path().join(format!("photos (recovered) ({number})"));
        assert!(task.detail.contains(out.to_str().unwrap()));
        assert_eq!(
            fs::read(out.join("album/good.txt")).unwrap(),
            b"complete file"
        );
        assert!(!out.join("last.txt").exists());
        assert!(!out.join("last.txt.hatchzip-part").exists());
        assert_eq!(fs::read(first.join("mine")).unwrap(), b"keep");
        assert_eq!(fs::read(&archive).unwrap(), original);
        assert!(!session::locate(&archive).unwrap().1.exists());
        if cut {
            shot(ui.window(), &format!("{tag}-recovery-result"));
        }
    }
    ui.hide().unwrap();

    // The right-click window checks first. A recovery must leave the
    // archive in place even though this extraction would have removed it.
    let settings = Settings {
        verify_first: true,
        ..stay_open()
    };
    let (ui, start) = task_window::build(one(TaskKind::ExtractTo, &archive), settings).unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(420.0, 300.0));
    start();
    let w = ui.as_weak();
    wait_until("verification to stop", move || {
        w.unwrap().get_task().phase == Phase::Failed
    });
    inside_window(&ui, "Recover what can be read");
    inside_window(&ui, "Open another archive…");
    assert!(!ui.get_task().can_retry);
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Retry")
            .next()
            .is_none()
    );
    let mut fixed = bytes.clone();
    fixed[at + 8] ^= 1;
    fs::write(&archive, &fixed).unwrap();
    ui.invoke_resume();
    assert_eq!(ui.get_task().phase, Phase::Failed);
    assert_eq!(fs::read(&archive).unwrap(), fixed);
    fs::write(&archive, &bytes).unwrap();
    shot(ui.window(), &format!("{tag}-recovery-check"));
    ui.invoke_recover();
    inside_window(&ui, "Cancel");
    let w = ui.as_weak();
    wait_until("recovery in the task window", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    inside_window(&ui, "Open folder");
    shot(ui.window(), &format!("{tag}-recovery-task"));
    assert_eq!(fs::read(&archive).unwrap(), bytes);
    assert_eq!(
        fs::read(dir.path().join("photos (recovered) (4)/album/good.txt")).unwrap(),
        b"complete file"
    );
    ui.hide().unwrap();
}

fn main_window_flow(scheme: ColorScheme, tag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let archive = make_zip(dir.path());
    let drops = Drops::default();
    let settings_file = dir.path().join("config/settings.json");
    let ui = main_window::build(
        None,
        &drops,
        Settings::default(),
        Some(settings_file.clone()),
    )
    .unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    assert_eq!(ui.get_screen(), Screen::Empty);
    assert_eq!(ui.get_keep_free(), "2");
    inside_window(&ui, "Drop an archive here");
    shot(ui.window(), &format!("{tag}-1-empty"));
    ui.set_drop_hover(true);
    inside_window(&ui, "Drop the archive to open it");
    shot(ui.window(), &format!("{tag}-1-drop-hover"));
    ui.set_drop_hover(false);

    // A file dropped on the window opens it.
    (drops.on_drop.borrow().as_ref().unwrap())(archive.clone());
    let w = ui.as_weak();
    wait_until("the archive to open", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    });
    assert!(ui.get_plan().fits, "{:?}", ui.get_plan().refusal);
    assert!(
        ui.get_summary().contains("35 entries"),
        "{}",
        ui.get_summary()
    );
    assert_eq!(
        ui.get_output(),
        dir.path().join("northwind").display().to_string()
    );
    let plan = ui.get_plan();
    assert!(ui.get_summary().contains(plan.output.as_str()));
    assert_eq!(
        plan.freed.as_str(),
        hatchzip_core::human(std::fs::metadata(&archive).unwrap().len())
    );
    assert_eq!(plan.keep, "2.0 GB");
    inside_window(&ui, "Fits in place");
    shot(ui.window(), &format!("{tag}-2-opened"));

    // The tree accepts arrows immediately after load, without a mouse click.
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::LeftArrow.into(),
    });
    assert_eq!(
        ui.get_entries()
            .iter()
            .map(|r| r.path.to_string())
            .collect::<Vec<_>>(),
        ["Northwind"]
    );
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::LeftArrow.into(),
    });
    assert_eq!(
        inside_window(&ui, "Northwind").accessible_item_selected(),
        Some(true)
    );
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::RightArrow.into(),
    });
    assert!(ui.get_entries().iter().any(|r| r.path == "Northwind/bin"));
    // Click a folder and navigate the same tree by keyboard.
    let window = ui.window();
    let folder = ElementHandle::find_by_accessible_label(&ui, "Northwind/bin")
        .next()
        .expect("the bin folder is visible");
    assert_eq!(folder.accessible_description().unwrap(), "Folder");
    assert_eq!(folder.accessible_expandable(), Some(true));
    assert_eq!(folder.accessible_expanded(), Some(false));
    assert_eq!(folder.accessible_item_selectable(), Some(true));
    assert_eq!(folder.accessible_item_selected(), Some(false));
    // Assistive technology can open and close a folder without a pointer.
    folder.invoke_accessible_expand_action();
    assert_eq!(folder.accessible_expanded(), Some(true));
    assert_eq!(folder.accessible_item_selected(), Some(true));
    assert!(
        ui.get_entries()
            .iter()
            .any(|r| r.path == "Northwind/bin/northwind")
    );
    // Expanding an open folder must not collapse it.
    folder.invoke_accessible_expand_action();
    assert_eq!(folder.accessible_expanded(), Some(true));
    assert!(
        ui.get_entries()
            .iter()
            .any(|r| r.path == "Northwind/bin/northwind")
    );
    folder.invoke_accessible_default_action();
    assert_eq!(folder.accessible_expanded(), Some(false));
    assert!(
        !ui.get_entries()
            .iter()
            .any(|r| r.path == "Northwind/bin/northwind")
    );
    let origin = folder.absolute_position();
    let size = folder.size();
    let pos =
        slint::LogicalPosition::new(origin.x + size.width / 2.0, origin.y + size.height / 2.0);
    window.dispatch_event(WindowEvent::PointerMoved { position: pos });
    window.dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    assert!(
        ui.get_entries()
            .iter()
            .any(|r| r.path == "Northwind/bin/northwind")
    );
    assert_eq!(folder.accessible_expanded(), Some(true));
    let file = ElementHandle::find_by_accessible_label(&ui, "Northwind/bin/northwind")
        .next()
        .expect("the file in the expanded folder is visible");
    assert_eq!(file.accessible_description().unwrap(), "File");
    assert_eq!(file.accessible_expandable(), Some(false));
    window.dispatch_event(WindowEvent::KeyPressed {
        text: Key::LeftArrow.into(),
    });
    assert!(
        !ui.get_entries()
            .iter()
            .any(|r| r.path == "Northwind/bin/northwind")
    );
    window.dispatch_event(WindowEvent::KeyPressed {
        text: Key::RightArrow.into(),
    });
    assert!(
        ui.get_entries()
            .iter()
            .any(|r| r.path == "Northwind/bin/northwind")
    );
    shot(ui.window(), &format!("{tag}-2-tree-expanded"));
    let key = |key: Key| {
        window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
    };
    let selected = |path: &str| {
        assert_eq!(
            inside_window(&ui, path).accessible_item_selected(),
            Some(true),
            "selection should be on {path}"
        );
    };
    selected("Northwind/bin");
    key(Key::RightArrow);
    selected("Northwind/bin/northwind");
    key(Key::RightArrow);
    selected("Northwind/bin/northwind");
    key(Key::LeftArrow);
    selected("Northwind/bin");
    assert_eq!(folder.accessible_expanded(), Some(true));
    key(Key::LeftArrow);
    assert_eq!(folder.accessible_expanded(), Some(false));
    key(Key::LeftArrow);
    selected("Northwind");
    key(Key::RightArrow);
    selected("Northwind/bin");
    window.dispatch_event(WindowEvent::KeyPressed {
        text: Key::DownArrow.into(),
    });
    selected("Northwind/data");
    window.dispatch_event(WindowEvent::KeyPressed {
        text: Key::RightArrow.into(),
    });
    assert!(
        ui.get_entries()
            .iter()
            .any(|r| r.path == "Northwind/data/level29.pak")
    );
    selected("Northwind/data");
    key(Key::RightArrow);
    selected("Northwind/data/level00.pak");
    for _ in 0..29 {
        window.dispatch_event(WindowEvent::KeyPressed {
            text: Key::DownArrow.into(),
        });
    }
    selected("Northwind/data/level29.pak");
    shot(ui.window(), &format!("{tag}-2-tree-scrolled"));
    key(Key::LeftArrow);
    selected("Northwind/data");
    assert_eq!(
        inside_window(&ui, "Northwind/data").accessible_expanded(),
        Some(true)
    );

    // Asking to keep 100 TB free makes it not fit, and says by how much.
    ui.set_keep_free("100000".into());
    ui.invoke_keep_free_edited("100000".into());
    let w = ui.as_weak();
    wait_until("the plan to say no", move || !w.unwrap().get_plan().fits);
    assert!(!ui.get_plan().fits);
    assert!(!ui.get_plan().short.is_empty());
    shot(ui.window(), &format!("{tag}-3-no-fit"));

    ui.invoke_keep_free_edited("not a number".into());
    assert!(!ui.get_keep_free_valid());
    ui.set_keep_free("0".into());
    ui.invoke_keep_free_edited("0".into());
    assert!(ui.get_keep_free_valid());
    let w = ui.as_weak();
    wait_until("the plan to fit again", move || w.unwrap().get_plan().fits);
    // Remembered for next time, in the file this window was given.
    wait_until("the settings to be saved", move || {
        Settings::load_from(&settings_file).keep_free == 0
    });

    ui.window().set_size(LogicalSize::new(640.0, 440.0));
    let measured = ui.get_plan();
    click_control(&ui, "Test");
    let w = ui.as_weak();
    wait_until("the test", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert!(ui.get_task().message == "Test passed: 35 entries verified.");
    // A task update that carries no plan of its own must not clear the
    // measured one, or Extract is disabled once the test is over.
    let plan = ui.get_plan();
    assert!(plan.ready, "the measured plan was cleared by a task update");
    assert_eq!(plan.needed, measured.needed);
    assert_eq!(plan.fits, measured.fits);
    inside_window(&ui, "Back");
    shot(ui.window(), &format!("{tag}-4-tested"));
    ui.invoke_back();
    assert_eq!(ui.get_task().phase, Phase::Idle);

    ui.set_verify_first(true);
    ui.invoke_verify_first_toggled();
    click_control(&ui, "Extract");
    // The first run that removes the archive says what a crash does first,
    // and nothing starts until it is answered.
    assert!(ui.get_safety_shown());
    assert_eq!(ui.get_task().phase, Phase::Idle);
    inside_window(&ui, "Don't show this again");
    shot(ui.window(), &format!("{tag}-4-safety-note"));
    let size = hatchzip_core::human(archive.metadata().unwrap().len());
    ui.invoke_safety_extract(true);
    assert!(!ui.get_safety_shown());
    let w = ui.as_weak();
    wait_until("the extraction", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    let out = dir.path().join("northwind");
    assert!(!archive.exists(), "the archive is gone once extracted");
    assert_eq!(
        std::fs::read(out.join("Northwind/data/level03.pak")).unwrap(),
        vec![3u8; 43_000]
    );
    assert_eq!(
        ui.get_task().message,
        "All entries were extracted. The archive was removed."
    );
    assert_eq!(ui.get_task().heading, "Extraction complete");
    let result = ui.get_task();
    assert_eq!(result.completed_space, size);
    let recent = ui.get_recent().row_data(0).unwrap();
    assert!(!recent.stopped);
    assert_eq!(recent.freed, size);
    ui.invoke_clear_recent();
    assert_eq!(ui.get_recent().row_count(), 0);
    assert!(out.join("Northwind/data/level03.pak").is_file());
    assert_eq!(result.released, size);
    assert_eq!(result.archive_share, 0.0);
    assert!(!result.available.is_empty());
    assert_eq!(
        ui.get_task().detail,
        format!("Destination: {}", out.display())
    );
    inside_window(&ui, "Open folder");
    inside_window(&ui, "Open another archive…");
    shot(ui.window(), &format!("{tag}-5-done"));

    ui.invoke_about();
    let about = main_window::about_window().expect("About opens from the menu");
    about.global::<Palette>().set_color_scheme(scheme);
    about.window().set_size(LogicalSize::new(420.0, 470.0));
    shot(about.window(), &format!("{tag}-6-about"));
    about.hide().unwrap();
    ui.hide().unwrap();
}

fn one(kind: TaskKind, archive: &Path) -> TaskArgs {
    TaskArgs {
        kind,
        archives: vec![archive.to_path_buf()],
        keep_archive: false,
    }
}

/// Settings for a flow that extracts in place but is not about the note
/// shown before the first such run.
fn seen_safety_note() -> Settings {
    Settings {
        safety_note_shown: true,
        ..Settings::default()
    }
}

/// The small window stays open when it is done, so a flow can read and
/// capture the finished state.
fn stay_open() -> Settings {
    Settings {
        close_when_done: false,
        ..Settings::default()
    }
}

/// "Extract here" on an archive of loose files puts them in a folder named
/// after it rather than among whatever is next to the archive. One folder at
/// the top goes next to the archive, as `keep_task_flow` checks.
fn here_flow() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("loose.zip");
    let mut w = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
    for name in ["readme.txt", "data/level.pak"] {
        w.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        w.write_all(name.as_bytes()).unwrap();
    }
    w.finish().unwrap();
    let (ui, start) =
        task_window::build(one(TaskKind::ExtractHere, &archive), stay_open()).unwrap();
    start();
    let w = ui.as_weak();
    wait_until("the extraction", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert!(dir.path().join("loose/readme.txt").exists());
    assert!(dir.path().join("loose/data/level.pak").exists());
    assert!(!dir.path().join("readme.txt").exists());
    assert_eq!(
        ui.get_task().detail,
        format!("Destination: {}", dir.path().join("loose").display())
    );
    ui.hide().unwrap();

    // "Extract files…" goes exactly where the person pointed the picker.
    let archive = make_zip(dir.path());
    let chosen = dir.path().join("elsewhere");
    std::fs::create_dir(&chosen).unwrap();
    let args = one(TaskKind::ExtractFiles(Some(chosen.clone())), &archive);
    let (ui, start) = task_window::build(args, stay_open()).unwrap();
    start();
    let w = ui.as_weak();
    wait_until("the extraction", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert!(chosen.join("Northwind/README.txt").exists());
    assert!(!archive.exists());
    ui.hide().unwrap();
    // Without a folder there is nothing to run.
    assert!(task_window::build(one(TaskKind::ExtractFiles(None), &archive), stay_open()).is_err());
}

/// A finished extraction offers the archives among the files it wrote, once,
/// and clicking the offer extracts each into its own folder.
fn nested_flow() {
    let dir = tempfile::tempdir().unwrap();
    let mut deeper = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    deeper
        .start_file("deep.txt", zip::write::SimpleFileOptions::default())
        .unwrap();
    deeper.write_all(b"deep").unwrap();
    let deeper = deeper.finish().unwrap().into_inner();
    let inner = dir.path().join("inner.zip");
    let mut w = zip::ZipWriter::new(std::fs::File::create(&inner).unwrap());
    w.start_file("inside.txt", zip::write::SimpleFileOptions::default())
        .unwrap();
    w.write_all(b"inside").unwrap();
    w.start_file("deeper.zip", zip::write::SimpleFileOptions::default())
        .unwrap();
    w.write_all(&deeper).unwrap();
    w.finish().unwrap();
    let inner_bytes = std::fs::read(&inner).unwrap();

    let outer = dir.path().join("game.zip");
    let mut w = zip::ZipWriter::new(std::fs::File::create(&outer).unwrap());
    w.start_file("data/inner.zip", zip::write::SimpleFileOptions::default())
        .unwrap();
    w.write_all(&inner_bytes).unwrap();
    w.finish().unwrap();

    let drops = Drops::default();
    let ui = main_window::build(
        Some(outer.clone()),
        &drops,
        Settings {
            keep_free: 0,
            safety_note_shown: true,
            ..Settings::default()
        },
        None,
    )
    .unwrap();
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    let w = ui.as_weak();
    wait_until("the archive to open", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    });
    assert!(ui.get_plan().fits, "{:?}", ui.get_plan().refusal);

    click_control(&ui, "Extract");
    let w = ui.as_weak();
    wait_until("the extraction", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert!(!outer.exists(), "the outer archive is gone");
    let nested = dir.path().join("game/data/inner.zip");
    assert!(nested.exists(), "the nested archive is in the output");
    assert_eq!(ui.get_task().inside, "Extract and remove 1 archive inside");
    inside_window(&ui, "Extract and remove 1 archive inside");
    // It still fits at the main window's smallest size, in English and in
    // Spanish, which is the widest.
    ui.window().set_size(LogicalSize::new(640.0, 440.0));
    inside_window(&ui, "Extract and remove 1 archive inside");
    ui.invoke_open_settings();
    let settings_window = main_window::settings_window().expect("Settings opens");
    settings_window.set_language_index(3);
    settings_window.invoke_choose_language(3);
    let spanish = ui
        .global::<hatchzip_gui::Messages>()
        .invoke_inside_count_remove(1, "1".into());
    assert_eq!(spanish, "Extraer y eliminar el archivo que contiene");
    let mut view = ui.get_task();
    view.inside = spanish.clone();
    ui.set_task(view);
    inside_window(&ui, spanish.as_str());
    settings_window.set_language_index(1);
    settings_window.invoke_choose_language(1);
    let english = ui
        .global::<hatchzip_gui::Messages>()
        .invoke_inside_count_remove(1, "1".into());
    let mut view = ui.get_task();
    view.inside = english;
    ui.set_task(view);
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    shot(ui.window(), "nested-1-offer");

    click_control(&ui, "Extract and remove 1 archive inside");
    let w = ui.as_weak();
    wait_until("the nested extraction", move || {
        let ui = w.unwrap();
        !nested.exists() && ui.get_task().phase == Phase::Done
    });
    assert_eq!(
        std::fs::read(dir.path().join("game/data/inner/inside.txt")).unwrap(),
        b"inside"
    );
    assert!(
        dir.path().join("game/data/inner/deeper.zip").exists(),
        "an archive inside the nested one stays where it landed"
    );
    assert!(!dir.path().join("game/data/inner/deeper").exists());
    assert_eq!(ui.get_task().inside, "", "one level only");
    shot(ui.window(), "nested-2-done");
    ui.hide().unwrap();
}

/// The right-click window offers the same archives when it is set to stay
/// open after the extraction.
fn nested_task_window_flow() {
    let dir = tempfile::tempdir().unwrap();
    let inner = dir.path().join("inner.zip");
    let mut w = zip::ZipWriter::new(std::fs::File::create(&inner).unwrap());
    w.start_file("inside.txt", zip::write::SimpleFileOptions::default())
        .unwrap();
    w.write_all(b"inside").unwrap();
    w.finish().unwrap();
    let inner_bytes = std::fs::read(&inner).unwrap();

    let outer = dir.path().join("game.zip");
    let mut w = zip::ZipWriter::new(std::fs::File::create(&outer).unwrap());
    w.start_file("data/inner.zip", zip::write::SimpleFileOptions::default())
        .unwrap();
    w.write_all(&inner_bytes).unwrap();
    w.finish().unwrap();

    // The task window follows the selected language; use the widest label.
    slint::select_bundled_translation("es").unwrap();
    let settings = Settings {
        keep_free: 0,
        ..stay_open()
    };
    let (ui, start) = task_window::build(one(TaskKind::ExtractTo, &outer), settings).unwrap();
    start();
    let w = ui.as_weak();
    wait_until("the extraction", move || {
        let t = w.unwrap().get_task();
        t.phase == Phase::Done || t.phase == Phase::Failed
    });
    assert_eq!(
        ui.get_task().phase,
        Phase::Done,
        "{}",
        ui.get_task().message
    );
    assert_eq!(
        ui.get_task().inside,
        "Extraer y eliminar el archivo que contiene"
    );
    assert!(!ui.get_task().completed_space.is_empty());
    for (width, height) in [(480.0, 320.0), (420.0, 270.0)] {
        ui.window().set_size(LogicalSize::new(width, height));
        for label in [
            "Cerrar",
            "Extraer y eliminar el archivo que contiene",
            "Abrir carpeta",
        ] {
            inside_window(&ui, label);
        }
        shot(ui.window(), &format!("nested-task-{width}x{height}"));
    }
    click_labelled(&ui, "Extraer y eliminar el archivo que contiene");
    let nested = dir.path().join("game/data/inner.zip");
    let w = ui.as_weak();
    wait_until("the nested extraction", move || {
        let ui = w.unwrap();
        !nested.exists() && ui.get_task().phase == Phase::Done
    });
    assert_eq!(
        std::fs::read(dir.path().join("game/data/inner/inside.txt")).unwrap(),
        b"inside"
    );
    ui.hide().unwrap();
}

/// By default the small window closes itself once everything is extracted,
/// as other extractors' do, but a test's result stays on screen.
fn close_flow() {
    let dir = tempfile::tempdir().unwrap();
    let archive = make_zip(dir.path());
    let (ui, start) =
        task_window::build(one(TaskKind::Test, &archive), Settings::default()).unwrap();
    start();
    let w = ui.as_weak();
    wait_until("the test", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert!(ui.window().is_visible(), "a test's result stays on screen");
    ui.hide().unwrap();

    let (ui, start) =
        task_window::build(one(TaskKind::ExtractTo, &archive), Settings::default()).unwrap();
    assert!(ui.window().is_visible());
    start();
    let w = ui.as_weak();
    wait_until("the extraction", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert!(!ui.window().is_visible(), "the window closed itself");
    assert!(dir.path().join("northwind/Northwind/README.txt").exists());
}

/// With "Remove the archive during extraction" cleared in the app, a plain
/// "Extract here" keeps the archive too, as other extractors always do.
fn keep_setting_flow() {
    let dir = tempfile::tempdir().unwrap();
    let archive = make_zip(dir.path());
    let before = std::fs::read(&archive).unwrap();
    let settings = Settings {
        keep_archive: true,
        ..stay_open()
    };
    let (ui, start) = task_window::build(one(TaskKind::ExtractHere, &archive), settings).unwrap();
    start();
    let w = ui.as_weak();
    wait_until("the extraction", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert_eq!(
        ui.get_task().message,
        "All entries were extracted. The archive was kept."
    );
    assert_eq!(std::fs::read(&archive).unwrap(), before);
    assert!(dir.path().join("Northwind/README.txt").exists());
    ui.hide().unwrap();
}

/// "Keep both" picked in Settings answers for every file already there
/// without asking: the person's file stays at its path and the archive's
/// copy lands beside it with a number, as the prompt's Keep both does.
fn keep_both_setting_flow() {
    let dir = tempfile::tempdir().unwrap();
    let archive = make_zip(dir.path());
    let drops = Drops::default();
    let file = dir.path().join("config/settings.json");
    let ui = main_window::build(None, &drops, seen_safety_note(), Some(file.clone())).unwrap();
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    ui.invoke_open_settings();
    let settings = main_window::settings_window().expect("Settings opens");
    settings.window().set_size(LogicalSize::new(720.0, 520.0));
    settings.set_section(1);
    settings.set_existing_index(3);
    settings.invoke_choose_existing(3);
    wait_until("Keep both to be saved", move || {
        std::fs::read_to_string(&file).is_ok_and(|s| s.contains(r#""existing_files": "keep_both""#))
    });
    shot(settings.window(), "settings-keep-both-en");
    // Arabic, right to left, from the Language list as a person would.
    settings.set_section(0);
    settings.set_language_index(2);
    settings.invoke_choose_language(2);
    settings.set_section(1);
    assert_eq!(settings.get_existing_index(), 3);
    shot(settings.window(), "settings-keep-both-ar");
    settings.set_section(0);
    settings.set_language_index(1);
    settings.invoke_choose_language(1);
    settings.hide().unwrap();

    (drops.on_drop.borrow().as_ref().unwrap())(archive.clone());
    let w = ui.as_weak();
    wait_until("the archive to open", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    });
    let out = PathBuf::from(ui.get_output().as_str());
    let readme = out.join("Northwind/README.txt");
    std::fs::create_dir_all(readme.parent().unwrap()).unwrap();
    std::fs::write(&readme, "mine").unwrap();
    click_control(&ui, "Extract");
    let w = ui.as_weak();
    wait_until("the extraction", move || {
        matches!(w.unwrap().get_task().phase, Phase::Done | Phase::Failed)
    });
    assert_eq!(ui.get_task().phase, Phase::Done, "{:?}", ui.get_task());
    assert!(!ui.get_replace_shown(), "Keep both never asks");
    assert_eq!(std::fs::read(&readme).unwrap(), b"mine");
    assert_eq!(
        std::fs::read(out.join("Northwind/README (2).txt")).unwrap(),
        b"Northwind demo build.\n"
    );
    assert_eq!(
        std::fs::read(out.join("Northwind/bin/northwind")).unwrap(),
        vec![7u8; 300_000]
    );
    assert!(!archive.exists());
    assert!(!hatchzip_core::replace::folder(&out).exists());
    ui.hide().unwrap();
}

/// Unticking "Remove the archive during extraction" plans for every file,
/// remembers the choice, and extracts without touching the archive.
fn keep_flow(scheme: ColorScheme, tag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let archive = make_zip(dir.path());
    let before = std::fs::read(&archive).unwrap();
    let settings_file = dir.path().join("config/settings.json");
    let drops = Drops::default();
    let ui = main_window::build(
        Some(archive.clone()),
        &drops,
        Settings {
            keep_free: 0,
            safety_note_shown: true,
            ..Settings::default()
        },
        Some(settings_file.clone()),
    )
    .unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    let w = ui.as_weak();
    wait_until("the archive to open", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    });
    assert!(ui.get_remove_archive(), "removing is the default");
    assert!(!ui.get_plan().keep_archive);

    ui.set_remove_archive(false);
    ui.invoke_remove_archive_toggled();
    let w = ui.as_weak();
    wait_until("the plan for keeping", move || {
        w.unwrap().get_plan().keep_archive
    });
    let plan = ui.get_plan();
    assert!(plan.fits, "{}", plan.refusal);
    assert_eq!(plan.needed, plan.normal, "keeping needs every file");
    assert_eq!(plan.freed, "0 B");
    inside_window(&ui, "Fits with a copy");
    assert!(plan.short.is_empty());
    shot(ui.window(), &format!("{tag}-17-keep-opened"));
    wait_until("the choice to be saved", move || {
        Settings::load_from(&settings_file).keep_archive
    });

    ui.invoke_extract();
    let w = ui.as_weak();
    wait_until("the extraction", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert_eq!(
        ui.get_task().message,
        "All entries were extracted. The archive was kept."
    );
    assert_eq!(std::fs::read(&archive).unwrap(), before);
    assert_eq!(
        std::fs::read(dir.path().join("northwind/Northwind/data/level07.pak")).unwrap(),
        vec![7u8; 47_000]
    );
    assert!(!session::locate(&archive).unwrap().1.exists());
    shot(ui.window(), &format!("{tag}-18-keep-done"));
    ui.hide().unwrap();
}

/// Two rows chosen in the tree, one with a click and one with Space,
/// extract through "Extract selected…" into the folder picked, and only
/// those, while the archive stays as it was although "Remove the archive
/// during extraction" is on.
fn selection_flow(scheme: ColorScheme, tag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let archive = make_zip(dir.path());
    let before = std::fs::read(&archive).unwrap();
    let drops = Drops::default();
    let ui = main_window::build(
        Some(archive.clone()),
        &drops,
        Settings {
            keep_free: 0,
            safety_note_shown: true,
            ..Settings::default()
        },
        None,
    )
    .unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    let w = ui.as_weak();
    wait_until("the archive to open", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    });
    assert!(ui.get_remove_archive());
    assert_eq!(ui.get_selection_count(), 0);
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Extract selected…")
            .next()
            .is_none(),
        "nothing chosen, nothing to offer"
    );

    // The single root opens by itself: Northwind, bin, data, README.txt.
    // A plain click only moves the cursor; Space chooses the row under it.
    click_control(&ui, "Northwind/README.txt");
    assert_eq!(ui.get_selection_count(), 0, "a plain click chooses nothing");
    let key = |key: Key| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
    };
    let chosen = |path: &str| inside_window(&ui, path).accessible_checked();
    key(Key::Space);
    assert_eq!(ui.get_selection_count(), 1);
    key(Key::UpArrow);
    key(Key::Space);
    assert_eq!(chosen("Northwind/data"), Some(true));
    key(Key::Space);
    assert_eq!(
        chosen("Northwind/data"),
        Some(false),
        "Space again takes the row out, although the cursor is on it"
    );
    assert_eq!(
        inside_window(&ui, "Northwind/data").accessible_item_selected(),
        Some(true),
        "the cursor is the selected item"
    );
    key(Key::Space);
    assert_eq!(ui.get_selection_count(), 2);
    for path in ["Northwind/README.txt", "Northwind/data"] {
        assert_eq!(chosen(path), Some(true), "{path} is chosen");
    }
    assert_eq!(chosen("Northwind/bin"), Some(false));
    // Extract still removes the archive, and the Remove box still says so,
    // while the footer says what the selection does.
    inside_window(
        &ui,
        "The archive is deleted as files are extracted. An interrupted extraction can be \
         resumed, and the archive can often be restored.",
    );
    inside_window(
        &ui,
        "2 items selected. Extracting the selection keeps the archive unchanged.",
    );
    // The switch that deletes the archive comes first, above Verify.
    assert!(
        inside_window(&ui, "Remove the archive during extraction")
            .absolute_position()
            .y
            < inside_window(&ui, "Verify archive before extracting")
                .absolute_position()
                .y,
        "Remove sits above Verify"
    );
    key(Key::Escape);
    assert_eq!(ui.get_selection_count(), 0, "Escape empties the selection");
    assert_eq!(chosen("Northwind/README.txt"), Some(false));
    key(Key::Space);
    key(Key::DownArrow);
    key(Key::Space);
    assert_eq!(ui.get_selection_count(), 2);

    // A click in the empty space below the rows empties the selection, as
    // in a file manager, but not with Ctrl, Cmd or Shift held, nor a click outside
    // the list.
    let last = inside_window(&ui, "Northwind/README.txt");
    let below = slint::LogicalPosition::new(
        last.absolute_position().x + last.size().width / 2.0,
        last.absolute_position().y + last.size().height * 2.5,
    );
    for (modifier, name) in [
        (Key::Control, "Ctrl"),
        (Key::Meta, "Cmd"),
        (Key::Shift, "Shift"),
    ] {
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: modifier.into(),
        });
        click_at(&ui, below);
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: modifier.into(),
        });
        assert_eq!(
            ui.get_selection_count(),
            2,
            "a click with {name} in empty space keeps the selection"
        );
    }
    for _ in 0..2 {
        click_control(&ui, "Verify archive before extracting");
    }
    assert_eq!(
        ui.get_selection_count(),
        2,
        "a click outside the list keeps the selection"
    );
    click_at(&ui, below);
    assert_eq!(
        ui.get_selection_count(),
        0,
        "a click in empty space empties the selection"
    );
    assert_eq!(chosen("Northwind/data"), Some(false));
    // The list keeps the keyboard: Space chooses the row under the cursor.
    key(Key::Space);
    assert_eq!(ui.get_selection_count(), 1);
    key(Key::UpArrow);
    key(Key::Space);
    assert_eq!(ui.get_selection_count(), 2);
    for path in ["Northwind/README.txt", "Northwind/data"] {
        assert_eq!(chosen(path), Some(true), "{path} is chosen");
    }

    inside_window(&ui, "Extract selected…");
    // With rows chosen the main button says it still takes everything.
    inside_window(&ui, "Extract all");
    shot(ui.window(), &format!("{tag}-21-selection"));

    // Moving the cursor to bin does not change the selection. Exercise the
    // shortcut and the real extraction, replacing only the native clipboard.
    key(Key::UpArrow);
    let copied = Rc::new(RefCell::new(Vec::new()));
    let capture = copied.clone();
    main_window::watch_clipboard(move |files| {
        capture.borrow_mut().extend_from_slice(files);
        Ok(())
    });
    key(Key::Control);
    type_text(&ui, "c");
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
    let w = ui.as_weak();
    wait_until("the clipboard copy", move || {
        !w.unwrap().get_open_entry_preparing()
    });
    let mut files = copied.take();
    files.sort();
    assert_eq!(files.len(), 2);
    assert!(files[0].ends_with("Northwind/README.txt"));
    assert_eq!(
        std::fs::read(&files[0]).unwrap(),
        b"Northwind demo build.\n"
    );
    assert!(files[1].ends_with("Northwind/data"));
    assert_eq!(
        std::fs::read(files[1].join("level00.pak")).unwrap(),
        vec![0; 40_000]
    );
    assert_eq!(std::fs::read(&archive).unwrap(), before);
    assert_eq!(ui.get_selection_count(), 2);
    let first = files[0].parent().unwrap().to_path_buf();

    // A failed write must discard only the new copy. Simulate the physical
    // C key that winit reports for Cyrillic с on a Russian keyboard.
    let capture = copied.clone();
    main_window::watch_clipboard(move |files| {
        capture.borrow_mut().extend_from_slice(files);
        anyhow::bail!("clipboard unavailable")
    });
    key(Key::Control);
    drops.on_copy_key.borrow().as_ref().unwrap()(true);
    type_text(&ui, "с");
    drops.on_copy_key.borrow().as_ref().unwrap()(false);
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
    let w = ui.as_weak();
    wait_until("the failed clipboard write", move || {
        !w.unwrap().get_open_entry_preparing()
    });
    let failed = copied.take();
    assert_eq!(failed.len(), 2);
    wait_until("discarding the failed copy", move || {
        !failed[0].parent().unwrap().exists()
    });
    assert!(first.join("README.txt").is_file());

    // The menu on a row outside the selection copies only that row.
    let capture = copied.clone();
    main_window::watch_clipboard(move |files| {
        capture.borrow_mut().extend_from_slice(files);
        Ok(())
    });
    let row = inside_window(&ui, "Northwind/bin");
    let (p, s) = (row.absolute_position(), row.size());
    let position = slint::LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0);
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Right,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Right,
    });
    key(Key::DownArrow);
    key(Key::Return);
    let w = ui.as_weak();
    wait_until("the context menu copy", move || {
        !w.unwrap().get_open_entry_preparing()
    });
    let files = copied.take();
    assert_eq!(files.len(), 1);
    assert!(files[0].ends_with("Northwind/bin"));
    assert!(files[0].join("northwind").is_file());
    assert_eq!(ui.get_selection_count(), 2);
    wait_until("discarding the replaced copy", move || !first.exists());

    // Dragging a chosen row out takes the whole selection, and any other
    // row goes alone. Watch the paths in place of the system drag.
    let dragged = Rc::new(RefCell::new(Vec::<Vec<String>>::new()));
    let d = dragged.clone();
    main_window::watch_drags(move |mut paths| {
        paths.sort();
        d.borrow_mut().push(paths);
    });
    ui.set_drag_out_available(true);
    let open = inside_window(&ui, "Northwind/bin").accessible_expanded();
    for label in ["Northwind/README.txt", "Northwind/bin"] {
        drag_row(&ui, label);
        let w = ui.as_weak();
        wait_until("the drag to end", move || w.unwrap().get_drag_row() < 0);
    }
    assert_eq!(
        *dragged.borrow(),
        [
            vec![
                "Northwind/README.txt".to_string(),
                "Northwind/data".to_string()
            ],
            vec!["Northwind/bin".to_string()],
        ]
    );
    assert_eq!(
        ui.get_selection_count(),
        2,
        "a drag's release chooses nothing"
    );
    assert_eq!(
        inside_window(&ui, "Northwind/bin").accessible_expanded(),
        open,
        "nor opens or closes the folder it started on"
    );
    // A move within the threshold is still a click.
    let row = inside_window(&ui, "Northwind/bin");
    let (p, s) = (row.absolute_position(), row.size());
    let at = slint::LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0);
    let near = slint::LogicalPosition::new(at.x + 3.0, at.y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: at });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: at,
        button: PointerEventButton::Left,
    });
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: near });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: near,
        button: PointerEventButton::Left,
    });
    assert_eq!(dragged.borrow().len(), 2, "no drag");
    assert_eq!(
        inside_window(&ui, "Northwind/bin").accessible_expanded(),
        open.map(|o| !o)
    );
    click_control(&ui, "Northwind/bin");
    ui.set_drag_out_available(false);

    let picked = dir.path().join("picked");
    let answer = picked.clone();
    main_window::answer_folder_picker(move || Some(answer.clone()));
    ui.invoke_extract_selected();
    let w = ui.as_weak();
    wait_until("the extraction of the selection", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert_eq!(
        ui.get_task().message,
        "The selected entries were extracted. The archive was kept."
    );
    assert_eq!(std::fs::read(&archive).unwrap(), before);
    assert_eq!(
        std::fs::read(picked.join("Northwind/README.txt")).unwrap(),
        b"Northwind demo build.\n"
    );
    for i in 0..30u8 {
        assert_eq!(
            std::fs::read(picked.join(format!("Northwind/data/level{i:02}.pak"))).unwrap(),
            vec![i; 40_000 + usize::from(i) * 1000]
        );
    }
    assert!(!picked.join("Northwind/bin").exists(), "bin was not chosen");
    assert!(!session::locate(&archive).unwrap().1.exists());
    shot(ui.window(), &format!("{tag}-22-selection-done"));
    ui.hide().unwrap();
}

fn type_text(ui: &MainWindow, text: &str) {
    for c in text.chars() {
        let text: slint::SharedString = c.to_string().into();
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    }
}

/// Ctrl+F, which Slint reads as Cmd+F on macOS.
fn find_shortcut(ui: &MainWindow) {
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Control.into(),
    });
    type_text(ui, "f");
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
}

/// The filter box over the tree: typed into, cleared with Escape, reached
/// with Ctrl+F from the footer, and "Extract selected…" taking only the
/// chosen rows it shows.
fn filter_flow(scheme: ColorScheme, tag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let archive = make_zip(dir.path());
    let ui = open_in_window(&archive);
    ui.global::<Palette>().set_color_scheme(scheme);
    let all = row_names(&ui);
    assert_eq!(
        all,
        [
            "Northwind",
            "Northwind/bin",
            "Northwind/data",
            "Northwind/README.txt"
        ]
    );
    // README.txt is chosen before filtering.
    click_control(&ui, "Northwind/README.txt");
    press(&ui, Key::Space);
    assert_eq!(ui.get_selection_count(), 1);

    // From a control in the footer, Ctrl+F goes to the box.
    for _ in 0..2 {
        click_control(&ui, "Verify archive before extracting");
    }
    find_shortcut(&ui);
    assert_eq!(focused(&ui), "Filter by name");
    type_text(&ui, "LEVEL0");
    assert_eq!(ui.get_filter_text(), "LEVEL0");
    let mut expected = vec!["Northwind".to_string(), "Northwind/data".to_string()];
    expected.extend((0..10).map(|i| format!("Northwind/data/level{i:02}.pak")));
    assert_eq!(row_names(&ui), expected, "case is ignored, folders open");
    // README.txt is hidden, so it is not part of what is extracted; with
    // nothing else chosen, the main button takes every row shown, the ten
    // files, and nothing else.
    assert_eq!(ui.get_selection_count(), 10);
    assert_eq!(
        ElementHandle::find_by_accessible_label(&ui, "Extract selected…").count(),
        1,
        "the main button, not a second one"
    );
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Extract all")
            .next()
            .is_none()
    );
    shot(ui.window(), &format!("{tag}-23-filter"));

    // A path matches too.
    press(&ui, Key::Escape);
    assert_eq!(row_names(&ui), all, "Escape clears the box");
    assert_eq!(ui.get_selection_count(), 1, "and the choice is back");
    inside_window(&ui, "Extract all");
    type_text(&ui, "data/level29");
    assert_eq!(
        row_names(&ui),
        ["Northwind", "Northwind/data", "Northwind/data/level29.pak"]
    );
    type_text(&ui, "x");
    assert!(row_names(&ui).is_empty());
    inside_window(&ui, "No entries match the filter.");
    shot(ui.window(), &format!("{tag}-24-filter-none"));
    press(&ui, Key::Escape);
    assert_eq!(row_names(&ui), all);
    // Escape in the box only cleared it; with the box empty, the next one
    // goes back to the list, where Escape empties the selection.
    assert_eq!(ui.get_selection_count(), 1);
    press(&ui, Key::Escape);
    assert_eq!(focused(&ui), "entry list");
    assert_eq!(ui.get_selection_count(), 1);
    press(&ui, Key::Escape);
    assert_eq!(ui.get_selection_count(), 0, "Escape on the list empties it");
    // README.txt chosen again, for the extraction below.
    click_control(&ui, "Northwind/README.txt");
    press(&ui, Key::Space);
    assert_eq!(ui.get_selection_count(), 1);

    // The main button under a filter extracts only the rows shown, keeping
    // the archive although "Remove the archive during extraction" is on.
    assert!(ui.get_remove_archive());
    let before = std::fs::read(&archive).unwrap();
    find_shortcut(&ui);
    type_text(&ui, "level0");
    let picked = dir.path().join("picked");
    let answer = picked.clone();
    main_window::answer_folder_picker(move || Some(answer.clone()));
    click_control(&ui, "Extract selected…");
    let w = ui.as_weak();
    wait_until("the extraction of the filtered rows", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    for i in 0..10u8 {
        assert_eq!(
            std::fs::read(picked.join(format!("Northwind/data/level{i:02}.pak"))).unwrap(),
            vec![i; 40_000 + usize::from(i) * 1000]
        );
    }
    assert!(
        !picked.join("Northwind/README.txt").exists(),
        "a chosen row the filter hid is not extracted"
    );
    assert!(!picked.join("Northwind/data/level10.pak").exists());
    assert!(!picked.join("Northwind/bin").exists());
    assert_eq!(std::fs::read(&archive).unwrap(), before);
    ui.hide().unwrap();
}

/// "Extract here (keep archive)" from the right-click menu.
fn keep_task_flow(scheme: ColorScheme, tag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let archive = make_zip(dir.path());
    let before = std::fs::read(&archive).unwrap();
    let args = TaskArgs {
        keep_archive: true,
        ..one(TaskKind::ExtractHere, &archive)
    };
    let (ui, start) = task_window::build(args, stay_open()).unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(480.0, 250.0));
    start();
    let w = ui.as_weak();
    wait_until("the task", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert_eq!(
        ui.get_task().message,
        "All entries were extracted. The archive was kept."
    );
    assert_eq!(std::fs::read(&archive).unwrap(), before);
    assert!(dir.path().join("Northwind/README.txt").exists());
    shot(ui.window(), &format!("{tag}-19-task-keep-done"));
    ui.hide().unwrap();
}

fn export_flow(scheme: ColorScheme, tag: &str) {
    for names in [
        ["takeout-001.zip", "takeout-002.zip"],
        ["photos.zip", "videos.zip"],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let archives = names.map(|name| dir.path().join(name));
        for (i, path) in archives.iter().enumerate() {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
            for (name, data) in [("same.txt", "same"), ("photo.jpg", names[i])] {
                zip.start_file(
                    format!("Takeout/Album/{name}"),
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
                zip.write_all(data.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        let args = TaskArgs {
            kind: TaskKind::ExtractTo,
            archives: archives.to_vec(),
            keep_archive: false,
        };
        let mut settings = stay_open();
        settings.existing_files = hatchzip_gui::settings::Existing::Replace;
        let (ui, start) = task_window::build(args, settings).unwrap();
        ui.global::<Palette>().set_color_scheme(scheme);
        start();
        let w = ui.as_weak();
        wait_until("export choice", move || w.unwrap().get_choosing_set());
        assert!(ui.get_merge_set());
        assert!(archives.iter().all(|p| p.exists()));
        let folder = if names[0] == "photos.zip" {
            "photos"
        } else {
            "takeout"
        };
        let destination = dir.path().join(folder);
        assert_eq!(ui.get_set_folder().as_str(), destination.to_str().unwrap());
        let out = destination.join("Takeout/Album");
        shot(ui.window(), &format!("{tag}-export-set"));
        ui.invoke_begin_set(true);
        let w = ui.as_weak();
        wait_until("merged export", move || {
            w.unwrap().get_task().step == "All 2 archives completed."
        });
        assert!(archives.iter().all(|p| !p.exists()));
        for (file, data) in [
            ("photo.jpg", names[0]),
            ("photo (2).jpg", names[1]),
            ("same.txt", "same"),
        ] {
            assert_eq!(std::fs::read(out.join(file)).unwrap(), data.as_bytes());
        }
        assert_eq!(std::fs::read_dir(out).unwrap().count(), 3);
        ui.hide().unwrap();
    }
}

/// Several archives from one right-click run in turn; one that fails makes
/// way for the next, and the end names it.
fn queue_flow(scheme: ColorScheme, tag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let names = ["Northwind-1.zip", "Northwind-2.zip", "Northwind-3.zip"];
    let archives: Vec<PathBuf> = names
        .iter()
        .map(|n| {
            let p = dir.path().join(n);
            std::fs::rename(make_zip(dir.path()), &p).unwrap();
            p
        })
        .collect();
    // Named twice, as a selection of every volume of a split set would be:
    // queued once.
    let mut twice = archives.clone();
    twice.push(archives[0].clone());
    let args = TaskArgs {
        kind: TaskKind::ExtractTo,
        archives: twice,
        keep_archive: false,
    };
    let (ui, start) = task_window::build(args, stay_open()).unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(480.0, 270.0));
    start();
    let w = ui.as_weak();
    wait_until("offer one folder", move || w.unwrap().get_choosing_set());
    assert!(ui.get_merge_set());
    assert_eq!(ui.get_set_count(), 3);
    ui.set_merge_set(false);
    ui.invoke_begin_set(false);
    let w = ui.as_weak();
    wait_until("every archive", move || {
        w.unwrap().get_task().step == "All 3 archives completed."
    });
    assert_eq!(ui.get_task().phase, Phase::Done);
    for (archive, folder) in archives
        .iter()
        .zip(["Northwind-1", "Northwind-2", "Northwind-3"])
    {
        assert!(!archive.exists());
        assert!(
            dir.path()
                .join(folder)
                .join("Northwind/README.txt")
                .exists()
        );
    }
    shot(ui.window(), &format!("{tag}-20-task-queue-done"));
    ui.hide().unwrap();

    // The second can't go where it should: a file is in the way, and the
    // person declines to replace it.
    let dir = tempfile::tempdir().unwrap();
    let archives: Vec<PathBuf> = names
        .iter()
        .map(|n| {
            let p = dir.path().join(n);
            std::fs::rename(make_zip(dir.path()), &p).unwrap();
            p
        })
        .collect();
    let blocker = dir.path().join("Northwind-2/Northwind/README.txt");
    std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
    std::fs::write(&blocker, b"mine").unwrap();
    let args = TaskArgs {
        kind: TaskKind::ExtractTo,
        archives: archives.clone(),
        keep_archive: false,
    };
    let (ui, start) = task_window::build(args, Settings::default()).unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(480.0, 270.0));
    start();
    let w = ui.as_weak();
    wait_until("offer one folder", move || w.unwrap().get_choosing_set());
    assert!(ui.get_merge_set());
    assert_eq!(ui.get_set_count(), 3);
    ui.set_merge_set(false);
    ui.invoke_begin_set(false);
    let w = ui.as_weak();
    wait_until("the second to ask", move || w.unwrap().get_replace_shown());
    ui.invoke_replace_cancel();
    let w = ui.as_weak();
    wait_until("the third to finish", move || {
        w.unwrap().get_task().step == "2 of 3 archives completed."
    });
    assert_eq!(ui.get_task().phase, Phase::Done);
    assert_eq!(
        ui.get_task().rest,
        "Not completed: Northwind-2.zip. Choosing the same menu entry for one again resumes it or shows why it stopped."
    );
    assert!(
        ui.window().is_visible(),
        "a summary with a failure stays on screen"
    );
    assert!(!archives[0].exists() && !archives[2].exists());
    assert!(archives[1].exists());
    assert!(dir.path().join("Northwind-3/Northwind/README.txt").exists());
    assert_eq!(std::fs::read(&blocker).unwrap(), b"mine");
    shot(ui.window(), &format!("{tag}-21-task-queue-stopped"));
    ui.hide().unwrap();
}

fn task_window_flow(scheme: ColorScheme, tag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let archive = make_zip(dir.path());
    let (ui, start) = task_window::build(one(TaskKind::ExtractTo, &archive), stay_open()).unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(480.0, 250.0));
    // Nothing happens before the window says go.
    assert_eq!(ui.get_task().phase, Phase::Checking);
    assert!(archive.exists());
    start();
    let w = ui.as_weak();
    wait_until("the task", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert!(dir.path().join("northwind/Northwind/README.txt").exists());
    assert!(!archive.exists());
    assert!(
        ui.get_task().space.starts_with("Required: "),
        "the plan stays in view: {}",
        ui.get_task().space
    );
    shot(ui.window(), &format!("{tag}-7-task-done"));
    ui.hide().unwrap();

    // A right-click test of an encrypted archive asks in the small window.
    let locked = tempfile::tempdir().unwrap();
    let archive = make_zip_with(locked.path(), Some(PASSWORD));
    let (ui, start) =
        task_window::build(one(TaskKind::Test, &archive), Settings::default()).unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(480.0, 250.0));
    start();
    let w = ui.as_weak();
    wait_until("the task's prompt", move || w.unwrap().get_password_shown());
    shot(ui.window(), &format!("{tag}-14-task-password"));
    ui.invoke_password_cancel();
    let w = ui.as_weak();
    wait_until("the task to give up", move || {
        w.unwrap().get_task().phase == Phase::Failed
    });
    assert_eq!(
        ui.get_task().message,
        "Test cancelled. The archive was not modified."
    );
    ui.hide().unwrap();
}

/// A right-click extraction over files already there asks about each one
/// until told to do the same for the rest, and touches nothing until every
/// answer is in. Skip keeps the existing file, and keep both adds the
/// archive's copy beside it.
fn replace_flow(scheme: ColorScheme, tag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let archive = make_zip(dir.path());
    let out = dir.path().join("northwind");
    let names = [
        "Northwind/README.txt",
        "Northwind/bin/northwind",
        "Northwind/data/level00.pak",
    ];
    for name in names {
        let path = out.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "old").unwrap();
    }

    for replace in [false, true] {
        let (ui, start) =
            task_window::build(one(TaskKind::ExtractTo, &archive), stay_open()).unwrap();
        ui.global::<Palette>().set_color_scheme(scheme);
        ui.window().set_size(LogicalSize::new(480.0, 270.0));
        start();
        let w = ui.as_weak();
        wait_until("the replace prompt", move || w.unwrap().get_replace_shown());
        let first = ui.get_replace_text().to_string();
        assert!(
            first.ends_with(&format!("' already exists in {}.", out.display())),
            "{first}"
        );
        assert_eq!(ui.get_replace_rest(), "Do the same for the next 2 files");
        assert!(
            ui.get_replace_note()
                .contains("the archive's copy is not kept")
        );
        if replace {
            // Skip the first, then keep both of the other two at once.
            ui.invoke_replace_answer(1, false);
            let w = ui.as_weak();
            let asked = first.clone();
            wait_until("the second question", move || {
                let ui = w.unwrap();
                ui.get_replace_shown() && ui.get_replace_text() != asked.as_str()
            });
            assert_eq!(ui.get_replace_rest(), "Do the same for the next file");
            ui.invoke_replace_answer(2, true);
            let w = ui.as_weak();
            wait_until("the task", move || {
                w.unwrap().get_task().phase == Phase::Done
            });
            for name in names {
                let path = out.join(name);
                assert_eq!(std::fs::read(&path).unwrap(), b"old", "{name}");
                let mut beside = path.file_stem().unwrap().to_os_string();
                beside.push(" (2)");
                if let Some(ext) = path.extension() {
                    beside.push(".");
                    beside.push(ext);
                }
                let beside = path.with_file_name(beside);
                // Windows shows the path with its own separator.
                let skipped = first.replace('\\', "/").contains(&format!("'{name}'"));
                assert_eq!(beside.exists(), !skipped, "{name}");
            }
            assert!(!archive.exists());
            assert!(!out.join(".hatchzip-replaced").exists());
        } else {
            shot(ui.window(), &format!("{tag}-15-task-replace"));
            ui.invoke_replace_cancel();
            let w = ui.as_weak();
            wait_until("the task to give up", move || {
                w.unwrap().get_task().phase == Phase::Failed
            });
            assert_eq!(
                ui.get_task().message,
                "Extraction cancelled. The archive was not modified."
            );
            for name in names {
                assert_eq!(std::fs::read(out.join(name)).unwrap(), b"old");
            }
            assert!(archive.exists());
        }
        ui.hide().unwrap();
    }
}

fn password_flow(scheme: ColorScheme, tag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let archive = make_zip_with(dir.path(), Some(PASSWORD));
    let drops = Drops::default();
    let ui = main_window::build(Some(archive.clone()), &drops, Settings::default(), None).unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(980.0, 660.0));

    let w = ui.as_weak();
    wait_until("the prompt", move || w.unwrap().get_password_shown());
    assert!(!ui.get_password_wrong());
    assert_eq!(ui.get_password_name(), "northwind.zip");
    shot(ui.window(), &format!("{tag}-11-password"));

    // Saved passwords are off, so the prompt doesn't offer to remember one.
    assert!(!ui.get_password_can_remember());
    ui.invoke_password_ok("not it".into(), false);
    assert!(
        !ui.get_password_shown(),
        "the prompt closes while it checks"
    );
    let w = ui.as_weak();
    wait_until("the prompt to come back", move || {
        let ui = w.unwrap();
        ui.get_password_shown() && ui.get_password_wrong()
    });
    shot(ui.window(), &format!("{tag}-12-password-wrong"));

    ui.invoke_password_ok(PASSWORD.into(), false);
    let w = ui.as_weak();
    wait_until("the archive to open", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    });

    // The password is remembered for this archive: testing doesn't ask.
    ui.invoke_test();
    let w = ui.as_weak();
    wait_until("the test", move || {
        let ui = w.unwrap();
        ui.get_task().phase == Phase::Done || ui.get_password_shown()
    });
    assert!(!ui.get_password_shown(), "asked twice");
    assert!(ui.get_task().message == "Test passed: 35 entries verified.");
    ui.hide().unwrap();
}

fn give_back_flow(scheme: ColorScheme, tag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let archive = make_zip(dir.path());
    // Start an extraction and stop before the first batch: the journal
    // exists, so the archive is half extracted.
    let (primary, paths) = session::locate(&archive).unwrap();
    let reads = Default::default();
    let State::Fresh(job, out) = session::open(
        &primary,
        &paths,
        session::Output::Default,
        None,
        true,
        None,
        &reads,
    )
    .unwrap() else {
        panic!("a new archive opens fresh");
    };
    session::begin(&job, &paths, out, false, None).unwrap();
    drop(job);

    let drops = Drops::default();
    let ui = main_window::build(Some(archive.clone()), &drops, Settings::default(), None).unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    let w = ui.as_weak();
    wait_until("the half-extracted archive", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    });
    assert_eq!(ui.get_mode(), hatchzip_gui::Mode::Resume);
    shot(ui.window(), &format!("{tag}-15-resume"));

    ui.invoke_give_back();
    let w = ui.as_weak();
    wait_until("the archive back", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    // Stopped before the first batch, so nothing was extracted to point to.
    assert_eq!(
        ui.get_task().message,
        "Extraction progress discarded. The archive was not modified, since nothing had been \
         extracted from it yet."
    );
    assert!(!paths.exists(), "the journal is gone");
    shot(ui.window(), &format!("{tag}-16-given-back"));

    // Looking again shows a normal archive.
    ui.invoke_back();
    let w = ui.as_weak();
    wait_until("the archive to reopen", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_mode() == hatchzip_gui::Mode::Fresh
    });
    ui.hide().unwrap();
}

/// The restore button works on the archive on screen. A run on one archive
/// remembers it in the runner; opening a half-extracted archive afterwards
/// must not bring that earlier one back to the button.
fn give_back_on_screen_flow(scheme: ColorScheme, tag: &str) {
    let a_dir = tempfile::tempdir().unwrap();
    let a = make_zip(a_dir.path());
    let b_dir = tempfile::tempdir().unwrap();
    let b = make_zip(b_dir.path());
    // B is half extracted before the window ever sees it.
    let (b_primary, b_paths) = session::locate(&b).unwrap();
    let reads = Default::default();
    let State::Fresh(job, out) = session::open(
        &b_primary,
        &b_paths,
        session::Output::Default,
        None,
        true,
        None,
        &reads,
    )
    .unwrap() else {
        panic!("a new archive opens fresh");
    };
    session::begin(&job, &b_paths, out, false, None).unwrap();
    drop(job);

    let drops = Drops::default();
    let ui = main_window::build(None, &drops, seen_safety_note(), None).unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(980.0, 660.0));

    // Extract A to the end: the runner now remembers A.
    (drops.on_drop.borrow().as_ref().unwrap())(a.clone());
    let w = ui.as_weak();
    wait_until("A to open", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened
            && ui.get_plan().ready
            && ui.get_mode() == hatchzip_gui::Mode::Fresh
    });
    ui.invoke_extract();
    let w = ui.as_weak();
    wait_until("A extracted", move || {
        w.unwrap().get_task().phase == Phase::Done
    });

    // Open B, which is half extracted, and ask for it back.
    (drops.on_drop.borrow().as_ref().unwrap())(b.clone());
    let w = ui.as_weak();
    wait_until("B to open", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_mode() == hatchzip_gui::Mode::Resume
    });
    ui.invoke_give_back();
    let w = ui.as_weak();
    wait_until("B restored", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert!(!b_paths.exists(), "B's journal is gone");
    assert!(b.exists(), "B is whole again");
    shot(ui.window(), &format!("{tag}-17-given-back-on-screen"));
    ui.hide().unwrap();
}

/// Only where the menu entries are plain files under `$XDG_DATA_HOME`, which
/// the test points at a temporary folder; elsewhere it would touch the real
/// registry. The switch lives in Settings, and the main window keeps its
/// state for the next time Settings opens.
fn shell_switch_flow(scheme: ColorScheme, tag: &str, data: &Path) {
    let drops = Drops::default();
    let ui = main_window::build(None, &drops, Settings::default(), None).unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    assert!(ui.get_shell_menu_available());
    ui.invoke_open_settings();
    let settings = main_window::settings_window().expect("Settings opens");
    assert!(settings.get_shell_menu_available());
    settings.set_section(2);

    settings.set_shell_menu_on(true);
    settings.invoke_shell_menu_toggled();
    let s = settings.as_weak();
    wait_until("the menu to be added", move || {
        s.unwrap().get_shell_notice() != ""
    });
    assert_eq!(settings.get_shell_notice(), "Context menu entries added.");
    assert!(!settings.get_shell_notice_bad());
    // The startup check, answering late, didn't flip the switch back.
    assert!(settings.get_shell_menu_on());
    assert!(ui.get_shell_menu_on());
    assert!(data.join("kio/servicemenus/hatchzip.desktop").exists());
    shot(settings.window(), &format!("{tag}-13-right-click-menu"));

    settings.set_shell_menu_on(false);
    settings.invoke_shell_menu_toggled();
    let s = settings.as_weak();
    wait_until("the menu to be removed", move || {
        s.unwrap().get_shell_notice() == "Context menu entries removed."
    });
    assert!(!ui.get_shell_menu_on());
    assert!(!data.join("kio/servicemenus/hatchzip.desktop").exists());
    settings.hide().unwrap();
    ui.hide().unwrap();
}

/// States a real run passes through too quickly to catch, drawn from the
/// values they would hold, only for looking at.
fn task_window_states(scheme: ColorScheme, tag: &str) {
    if std::env::var_os("HATCHZIP_GUI_SHOTS").is_none() {
        return;
    }
    let ui = TaskWindow::new().unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(480.0, 230.0));
    ui.show().unwrap();
    let base = TaskView {
        heading: "Extracting Northwind-1.4.7z".into(),
        detail: "Destination: /home/sam/Games/Northwind-1.4".into(),
        space: "Required: 3.1 GB. Available: 21.3 GB.".into(),
        fraction: 0.42,
        amounts: "12.6 GB of 30.0 GB".into(),
        archive_left: "Archive remaining: 17.1 GB".into(),
        ..Default::default()
    };
    ui.set_task(TaskView {
        phase: Phase::Working,
        rate: "182.4 MB/s, about 2 minutes remaining".into(),
        ..base.clone()
    });
    shot(ui.window(), &format!("{tag}-8-task-working"));
    ui.set_task(TaskView {
        phase: Phase::Paused,
        heading: "Extraction paused".into(),
        message: "Progress is saved. The extraction can be resumed now or later.".into(),
        ..base.clone()
    });
    shot(ui.window(), &format!("{tag}-9-task-paused"));
    ui.set_plan(PlanView {
        ready: true,
        free: "21.3 GB".into(),
        needed: "30.4 GB".into(),
        keep: "2.0 GB".into(),
        short: "11.1 GB".into(),
        note_solid: true,
        ..Default::default()
    });
    ui.set_task(TaskView {
        phase: Phase::NoSpace,
        heading: "Insufficient disk space".into(),
        can_retry: true,
        ..base
    });
    shot(ui.window(), &format!("{tag}-10-task-no-space"));
    ui.hide().unwrap();
}

/// Clicks the control whose accessible label is `label`, after checking it
/// sits entirely inside the window.
fn click_labelled(ui: &TaskWindow, label: &str) {
    let element = inside_window(ui, label);
    let p = element.absolute_position();
    let s = element.size();
    let at = slint::LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: at });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: at,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: at,
        button: PointerEventButton::Left,
    });
}

/// When the reserve is the only thing in the way, the window offers the
/// largest one that still fits, and the button runs the extraction with it.
fn reserve_offer_flow(scheme: ColorScheme, tag: &str) {
    let ui = TaskWindow::new().unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(480.0, 270.0));
    let clicked = Rc::new(Cell::new(false));
    let flag = clicked.clone();
    ui.on_lower_reserve(move || flag.set(true));
    let base = TaskView {
        phase: Phase::NoSpace,
        heading: "Insufficient disk space".into(),
        message: "Insufficient disk space. 1.4 GB more is required.".into(),
        can_retry: true,
        ..Default::default()
    };
    ui.set_plan(PlanView {
        ready: true,
        free: "1.4 GB".into(),
        needed: "842.5 MB".into(),
        keep: "2.0 GB".into(),
        left: "557.5 MB".into(),
        ..Default::default()
    });
    ui.set_task(TaskView {
        lower_reserve: true,
        reserve_amount: "500.0 MB".into(),
        ..base.clone()
    });
    ui.show().unwrap();
    shot(ui.window(), &format!("{tag}-15-task-lower-reserve"));
    click_labelled(&ui, "Extract with 500.0 MB reserved");
    assert!(clicked.get(), "the offer must run the extraction");
    // Without an offer the button is not there at all.
    ui.set_task(base);
    let _ = ui.window().take_snapshot().unwrap();
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Extract with 500.0 MB reserved")
            .next()
            .is_none()
    );

    // The offer speaks the language the rest of the window does.
    slint::select_bundled_translation("es").unwrap();
    ui.set_task(TaskView {
        lower_reserve: true,
        reserve_amount: "500.0 MB".into(),
        heading: "Espacio en disco insuficiente".into(),
        phase: Phase::NoSpace,
        ..Default::default()
    });
    clicked.set(false);
    shot(ui.window(), &format!("{tag}-16-task-lower-reserve-es"));
    click_labelled(&ui, "Extraer con 500.0 MB reservados");
    assert!(clicked.get(), "the translated offer must run it too");
    slint::select_bundled_translation("en").unwrap();
    ui.hide().unwrap();
}

/// A run that stopped at a damaged entry offers to go past it. Removing the
/// archive's data asks first; a kept archive does not, and a finished run
/// lists the entries and where the list is.
fn damaged_offer_flow(scheme: ColorScheme, tag: &str) {
    let ui = TaskWindow::new().unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(480.0, 270.0));
    let went = Rc::new(Cell::new(0));
    let count = went.clone();
    ui.on_skip_damaged(move || count.set(count.get() + 1));
    let failed = TaskView {
        phase: Phase::Failed,
        heading: "Extraction failed".into(),
        message: "Progress is saved; the extraction can be resumed.".into(),
        can_retry: true,
        damaged_offer: true,
        damaged_confirm: true,
        damaged_note: "An entry in the archive is damaged.".into(),
        ..Default::default()
    };
    ui.set_task(failed.clone());
    ui.show().unwrap();
    shot(ui.window(), &format!("{tag}-17-task-damaged-offer"));
    click_labelled(&ui, "Continue past damaged entries");
    assert_eq!(went.get(), 0, "removing data is asked about first");
    shot(ui.window(), &format!("{tag}-18-task-damaged-confirm"));
    // Changing one's mind goes back to the choices.
    click_labelled(&ui, "Cancel");
    assert_eq!(went.get(), 0);
    click_labelled(&ui, "Continue past damaged entries");
    click_labelled(&ui, "Remove their data and continue");
    assert_eq!(went.get(), 1);

    // With the archive kept nothing is removed, so there is nothing to ask.
    ui.set_task(TaskView {
        damaged_confirm: false,
        ..failed
    });
    click_labelled(&ui, "Continue past damaged entries");
    assert_eq!(went.get(), 2);

    // The finished run lists what it went past, and where the list is.
    ui.set_task(TaskView {
        phase: Phase::Done,
        heading: "Extraction complete".into(),
        message: "Extraction complete except for the damaged entries.".into(),
        can_open_folder: true,
        damaged_summary: "2 entries are damaged in the archive and were not extracted whole."
            .into(),
        damaged_list: "data/a.bin: all 10.0 KB saved as data/a.bin.damaged, but its data does not match its checksum, so part of it is wrong.\ndata/b.bin: lost with nothing saved, since it follows a damaged entry in the same solid block.".into(),
        damaged_where: "This list is saved in /home/sam/out/hatchzip-damaged-entries.txt.".into(),
        ..Default::default()
    });
    shot(ui.window(), &format!("{tag}-19-task-damaged-done"));
    let _ = ui.window().take_snapshot().unwrap();
    assert!(
        ElementHandle::find_by_accessible_label(
            &ui,
            "This list is saved in /home/sam/out/hatchzip-damaged-entries.txt."
        )
        .next()
        .is_some()
    );

    // The offer speaks the language of the window.
    slint::select_bundled_translation("es").unwrap();
    ui.set_task(TaskView {
        phase: Phase::Failed,
        can_retry: true,
        damaged_offer: true,
        damaged_confirm: true,
        ..Default::default()
    });
    click_labelled(&ui, "Continuar sin las entradas dañadas");
    shot(ui.window(), &format!("{tag}-20-task-damaged-confirm-es"));
    click_labelled(&ui, "Eliminar sus datos y continuar");
    assert_eq!(went.get(), 3);
    slint::select_bundled_translation("en").unwrap();
    ui.hide().unwrap();
}

fn tree_accessibility_edges(scheme: ColorScheme) {
    let ui = MainWindow::new().unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.set_screen(Screen::Opened);
    ui.show().unwrap();
    // Realize the empty list before sending a key to its FocusScope.
    let _ = ui.window().take_snapshot().unwrap();
    for key in [Key::LeftArrow, Key::RightArrow, Key::DownArrow] {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
    }
    assert_eq!(ui.get_entries().row_count(), 0);
    ui.set_entries(
        Rc::new(slint::VecModel::from(vec![
            EntryRow {
                name: "folder".into(),
                path: "folder".into(),
                dir: true,
                ..Default::default()
            },
            EntryRow {
                name: "shortcut".into(),
                path: "shortcut".into(),
                size: "translated link text".into(),
                link: true,
                ..Default::default()
            },
            EntryRow {
                name: "file".into(),
                path: "file".into(),
                size: "link".into(),
                ..Default::default()
            },
        ]))
        .into(),
    );
    // Down on the empty model must not leave a negative selection behind.
    let folder = ElementHandle::find_by_accessible_label(&ui, "folder")
        .next()
        .unwrap();
    assert_eq!(folder.accessible_item_selected(), Some(true));
    // Descriptions follow the row kind, even when display text changes.
    let link = ElementHandle::find_by_accessible_label(&ui, "shortcut")
        .next()
        .unwrap();
    assert_eq!(link.accessible_description().unwrap(), "Link");
    let file = ElementHandle::find_by_accessible_label(&ui, "file")
        .next()
        .unwrap();
    assert_eq!(file.accessible_description().unwrap(), "File");
    ui.hide().unwrap();
}

/// A folder of a few files of different kinds, nested, for packing.
fn make_folder(dir: &Path) -> PathBuf {
    let folder = dir.join("Photos");
    for sub in ["2023", "2024/raw", "empty"] {
        std::fs::create_dir_all(folder.join(sub)).unwrap();
    }
    std::fs::write(folder.join("notes.txt"), b"Trip notes.\n").unwrap();
    std::fs::write(folder.join("blank"), b"").unwrap();
    for i in 0..12u32 {
        let data: Vec<u8> = (0..20_000 + i * 700)
            .map(|n| (n.wrapping_mul(2_654_435_761u32.wrapping_add(i)) >> 13) as u8)
            .collect();
        let sub = if i % 2 == 0 { "2023" } else { "2024/raw" };
        std::fs::write(folder.join(sub).join(format!("img{i:02}.jpg")), data).unwrap();
    }
    folder
}

/// A file's bytes and when it was last modified; `None` for a folder.
type Contents = Option<(Vec<u8>, std::time::SystemTime)>;

/// Every file and folder under `root` by path, with what it holds: anything
/// a pack might touch.
fn manifest(root: &Path) -> Vec<(PathBuf, Contents)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).unwrap() {
            let path = e.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let rel = path.strip_prefix(root).unwrap().to_path_buf();
            if meta.is_dir() {
                stack.push(path);
                out.push((rel, None));
            } else {
                out.push((
                    rel,
                    Some((std::fs::read(&path).unwrap(), meta.modified().unwrap())),
                ));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Every file of `pristine` is in `archive` under its path in the folder,
/// with the same bytes, and the archive holds no other file.
fn archive_matches(archive: &Path, pristine: &Path) {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(archive).unwrap()).unwrap();
    let mut files = 0;
    for (rel, data) in manifest(pristine) {
        let Some((bytes, _)) = data else { continue };
        let name = rel.to_string_lossy().replace('\\', "/");
        let mut entry = zip
            .by_name(&name)
            .unwrap_or_else(|e| panic!("{name} missing from the archive: {e}"));
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut got).unwrap();
        assert!(got == bytes, "{name} differs from the original");
        files += 1;
    }
    let in_zip = (0..zip.len())
        .filter(|&i| !zip.by_index(i).unwrap().is_dir())
        .count();
    assert_eq!(in_zip, files, "the archive holds only the folder's files");
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let target = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &target);
        } else {
            std::fs::copy(e.path(), &target).unwrap();
        }
    }
}

fn pack_phase(ui: &MainWindow) -> PackPhase {
    ui.get_pack().phase
}

/// Packs a folder from the main window both ways: keeping it, which leaves
/// every file as it was; asking to remove its files and cancelling, which
/// changes nothing; and removing them, paused halfway and continued from
/// the screen the folder opens on again, into a ZIP holding every byte.
fn pack_flow(scheme: ColorScheme, tag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let folder = make_folder(dir.path());
    let pristine = dir.path().join("pristine");
    copy_tree(&folder, &pristine);
    let before = manifest(&folder);
    let archive = std::fs::canonicalize(dir.path())
        .unwrap()
        .join("Photos.zip");
    let journal = archive.with_file_name("Photos.zip.hatchzip-pack");
    let drops = Drops::default();
    let settings = Settings {
        keep_free: 0,
        safety_note_shown: true,
        ..Settings::default()
    };
    let ui = main_window::build(None, &drops, settings, None).unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    inside_window(&ui, "Pack a folder…");

    // Picking a folder shows its plan; nothing is written.
    let picked = folder.clone();
    main_window::answer_folder_picker(move || Some(picked.clone()));
    ui.invoke_pack_folder();
    let w = ui.as_weak();
    wait_until("the pack plan", move || {
        pack_phase(&w.unwrap()) == PackPhase::Idle
    });
    let view = ui.get_pack();
    assert_eq!(view.error, "", "{}", view.error);
    assert_eq!(ui.get_screen(), Screen::Pack);
    // Where the archive goes, as a person reads and types paths: never the
    // `\\?\` form a canonical path takes on Windows.
    assert!(
        !view.archive.starts_with(r"\\?\"),
        "shown verbatim: {}",
        view.archive
    );
    let shown = Path::new(view.archive.as_str());
    assert_eq!(shown.file_name(), archive.file_name());
    assert_eq!(
        std::fs::canonicalize(shown.parent().unwrap()).unwrap(),
        archive.parent().unwrap(),
        "{}",
        view.archive
    );
    assert_eq!(view.files, 14);
    assert!(view.keep_plan.fits && view.remove_plan.fits);
    assert!(!ui.get_pack_remove(), "the folder is kept by default");
    inside_window(&ui, "The folder is left exactly as it is.");
    shot(ui.window(), &format!("{tag}-pack-1-plan"));

    // Kept: the archive appears and the folder is exactly as it was.
    click_control(&ui, "Pack");
    let w = ui.as_weak();
    wait_until("the pack that keeps the folder", move || {
        matches!(pack_phase(&w.unwrap()), PackPhase::Done | PackPhase::Failed)
    });
    assert_eq!(
        pack_phase(&ui),
        PackPhase::Done,
        "{}",
        ui.get_pack().message
    );
    inside_window(&ui, "Photos.zip was created. The folder was not changed.");
    shot(ui.window(), &format!("{tag}-pack-2-kept"));
    assert!(manifest(&folder) == before, "keeping the folder changed it");
    archive_matches(&archive, &pristine);
    assert!(!journal.exists());
    click_control(&ui, "Back");
    assert_eq!(ui.get_screen(), Screen::Empty);
    std::fs::remove_file(&archive).unwrap();

    // Asked to remove the files, then cancelled: nothing changes. A wrong
    // name typed into the prompt starts nothing either.
    (drops.on_drop.borrow().as_ref().unwrap())(folder.clone());
    let w = ui.as_weak();
    wait_until("the pack plan again", move || {
        pack_phase(&w.unwrap()) == PackPhase::Idle
    });
    ui.set_pack_remove(true);
    ui.invoke_pack_remove_toggled();
    inside_window(
        &ui,
        "Each file is removed only after it is in the archive, flushed to disk and compared with the original. Files are not moved to the trash: the ZIP becomes the only copy.",
    );
    shot(ui.window(), &format!("{tag}-pack-3-remove-chosen"));
    click_control(&ui, "Pack and remove files…");
    assert!(ui.get_pack_confirm_shown(), "removing files asks first");
    inside_window(&ui, "To go ahead, type the folder's name: Photos");
    shot(ui.window(), &format!("{tag}-pack-4-confirm"));
    ui.invoke_pack_confirmed("photos".into());
    assert_eq!(
        pack_phase(&ui),
        PackPhase::Idle,
        "a wrong name starts nothing"
    );
    // The form behind the confirmation also has a Cancel button.
    let cancel = ElementHandle::find_by_element_id(&ui, "PackConfirm::cancel-button")
        .next()
        .expect("the confirmation has a Cancel button");
    assert_eq!(cancel.accessible_label().unwrap(), "Cancel");
    click_element(&ui, cancel);
    assert!(!ui.get_pack_confirm_shown());
    assert_eq!(pack_phase(&ui), PackPhase::Idle);
    assert!(manifest(&folder) == before, "cancelling changed the folder");
    assert!(
        !archive.exists() && !journal.exists(),
        "cancelling wrote something"
    );

    // Removing, a file a batch, paused after it started: what is packed is
    // out of the folder, and the rest is still there.
    // SAFETY: the test is one thread at this point, and the engine reads the
    // knob only while it runs.
    unsafe { std::env::set_var("HATCHZIP_BATCH_ENTRIES", "1") };
    click_control(&ui, "Pack and remove files…");
    ui.invoke_pack_confirmed("Photos".into());
    assert!(!ui.get_pack_confirm_shown());
    assert_eq!(pack_phase(&ui), PackPhase::Working);
    ui.invoke_pack_pause();
    let w = ui.as_weak();
    wait_until("the pack to pause", move || {
        !matches!(
            pack_phase(&w.unwrap()),
            PackPhase::Working | PackPhase::Pausing
        )
    });
    unsafe { std::env::remove_var("HATCHZIP_BATCH_ENTRIES") };
    assert_eq!(
        pack_phase(&ui),
        PackPhase::Paused,
        "{}",
        ui.get_pack().message
    );
    assert!(ui.get_pack().resumable);
    assert!(journal.exists(), "a paused pack keeps its journal");
    shot(ui.window(), &format!("{tag}-pack-5-paused"));

    // Back looks at the folder again, which opens on the interrupted pack,
    // as it would after a crash: going on asks nothing more.
    click_control(&ui, "Back");
    let w = ui.as_weak();
    wait_until("the interrupted pack", move || {
        pack_phase(&w.unwrap()) == PackPhase::Idle
    });
    assert!(ui.get_pack().resuming, "{}", ui.get_pack().error);
    shot(ui.window(), &format!("{tag}-pack-6-resume"));
    click_control(&ui, "Continue packing");
    assert!(!ui.get_pack_confirm_shown());
    let w = ui.as_weak();
    wait_until("the pack to finish", move || {
        matches!(pack_phase(&w.unwrap()), PackPhase::Done | PackPhase::Failed)
    });
    assert_eq!(
        pack_phase(&ui),
        PackPhase::Done,
        "{}",
        ui.get_pack().message
    );
    inside_window(
        &ui,
        "Photos.zip was created. The files were removed from the folder.",
    );
    shot(ui.window(), &format!("{tag}-pack-7-removed"));
    assert!(
        !folder.exists(),
        "every file went, and the empty folder with them"
    );
    assert!(!journal.exists());
    archive_matches(&archive, &pristine);
    // Info-ZIP takes no `\\?\` path, which a canonical one is on Windows.
    if let Ok(out) = std::process::Command::new("unzip")
        .arg("-t")
        .arg(dir.path().join("Photos.zip"))
        .output()
    {
        assert!(
            out.status.success(),
            "unzip -t: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    click_control(&ui, "Back");
    assert_eq!(ui.get_screen(), Screen::Empty);

    // Continue packing on a paused screen whose journal went behind its
    // back, as `hatchzip pack --restore` or `--finish` in a terminal would
    // leave it: nothing starts, nothing is removed, and the folder is shown
    // again as a fresh plan that keeps it, with no prompt skipped.
    let dir = tempfile::tempdir().unwrap();
    let folder = make_folder(dir.path());
    let archive = std::fs::canonicalize(dir.path())
        .unwrap()
        .join("Photos.zip");
    let journal = archive.with_file_name("Photos.zip.hatchzip-pack");
    let work = archive.with_file_name("Photos.zip.hatchzip-packing");
    (drops.on_drop.borrow().as_ref().unwrap())(folder.clone());
    let w = ui.as_weak();
    wait_until("the second folder's plan", move || {
        pack_phase(&w.unwrap()) == PackPhase::Idle
    });
    ui.set_pack_remove(true);
    ui.invoke_pack_remove_toggled();
    click_control(&ui, "Pack and remove files…");
    ui.invoke_pack_confirmed("Photos".into());
    ui.invoke_pack_pause();
    let w = ui.as_weak();
    wait_until("the second pack to pause", move || {
        !matches!(
            pack_phase(&w.unwrap()),
            PackPhase::Working | PackPhase::Pausing
        )
    });
    assert_eq!(
        pack_phase(&ui),
        PackPhase::Paused,
        "{}",
        ui.get_pack().message
    );
    assert!(
        ui.get_pack().resumable,
        "the screen offers Continue packing"
    );
    let paused = manifest(&folder);
    std::fs::remove_file(&journal).unwrap();
    let _ = std::fs::remove_file(&work);
    std::fs::write(folder.join("new since.txt"), b"added after the pause\n").unwrap();
    let now = manifest(&folder);
    assert!(now.len() == paused.len() + 1);
    click_control(&ui, "Continue packing");
    let w = ui.as_weak();
    wait_until("the stale Continue to be refused", move || {
        let ui = w.unwrap();
        ui.get_pack().phase == PackPhase::Idle && !ui.get_pack().resuming
    });
    assert!(!ui.get_pack_confirm_shown());
    assert!(!ui.get_pack_remove(), "back to keeping the folder");
    assert!(
        manifest(&folder) == now,
        "a stale Continue changed the folder"
    );
    assert!(
        !archive.exists() && !journal.exists() && !work.exists(),
        "a stale Continue wrote a pack"
    );
    shot(ui.window(), &format!("{tag}-pack-8-stale-continue"));
    ui.hide().unwrap();
    pack_identity_flow(scheme, tag);
}

/// The files and what each holds, not when it was changed: what a restore
/// must bring back.
fn contents(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    manifest(root)
        .into_iter()
        .map(|(p, c)| (p, c.map(|(bytes, _)| bytes)))
        .collect()
}

/// Puts another folder where `folder` was and returns where the original
/// went, so a path names something else than what the screen showed.
fn swap_folder(folder: &Path) -> PathBuf {
    let moved = folder.with_file_name("Photos-moved");
    std::fs::rename(folder, &moved).unwrap();
    std::fs::create_dir(folder).unwrap();
    std::fs::write(folder.join("other.txt"), b"a different folder\n").unwrap();
    moved
}

fn unswap_folder(folder: &Path, moved: &Path) {
    std::fs::remove_dir_all(folder).unwrap();
    std::fs::rename(moved, folder).unwrap();
}

fn wait_for_notice(ui: &MainWindow, what: &str) {
    let w = ui.as_weak();
    wait_until(what, move || {
        let ui = w.unwrap();
        ui.get_pack().phase == PackPhase::Idle && !ui.get_notice().is_empty()
    });
}

/// A run, Put the files back and an interrupted restore each act only on
/// the folder the screen showed: another folder put at its path since is
/// left alone and the screen says so, and a restore that stopped is offered
/// to the end.
fn pack_identity_flow(scheme: ColorScheme, tag: &str) {
    let dir = tempfile::tempdir().unwrap();
    // Enough files, packed one a batch, for a pause to land halfway.
    let folder = dir.path().join("Photos");
    std::fs::create_dir(&folder).unwrap();
    for i in 0..200u32 {
        std::fs::write(folder.join(format!("p{i:03}.txt")), format!("photo {i}\n")).unwrap();
    }
    let pristine = contents(&folder);
    let archive = std::fs::canonicalize(dir.path())
        .unwrap()
        .join("Photos.zip");
    let journal = archive.with_file_name("Photos.zip.hatchzip-pack");
    let drops = Drops::default();
    let settings = Settings {
        keep_free: 0,
        safety_note_shown: true,
        ..Settings::default()
    };
    let ui = main_window::build(None, &drops, settings, None).unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    let open = |ui: &MainWindow| {
        ui.set_notice("".into());
        (drops.on_drop.borrow().as_ref().unwrap())(folder.clone());
        let w = ui.as_weak();
        wait_until("the plan", move || {
            pack_phase(&w.unwrap()) == PackPhase::Idle
        });
    };

    // The folder shown is swapped for another before the typed name: the
    // run packs neither.
    open(&ui);
    let moved = swap_folder(&folder);
    let (other, original) = (manifest(&folder), manifest(&moved));
    ui.set_pack_remove(true);
    ui.invoke_pack_remove_toggled();
    click_control(&ui, "Pack and remove files…");
    ui.invoke_pack_confirmed("Photos".into());
    wait_for_notice(&ui, "the swapped folder to be refused");
    inside_window(
        &ui,
        "The folder changed after its plan was shown, so nothing was packed. Look at the plan again before packing.",
    );
    assert!(!ui.get_pack_remove());
    assert!(
        manifest(&folder) == other,
        "the folder put there was changed"
    );
    assert!(manifest(&moved) == original, "the folder shown was changed");
    assert!(!archive.exists() && !journal.exists());
    shot(ui.window(), &format!("{tag}-pack-9-folder-changed"));
    unswap_folder(&folder, &moved);

    // A pack paused halfway: some files are in the archive and out of the
    // folder.
    open(&ui);
    ui.set_pack_remove(true);
    ui.invoke_pack_remove_toggled();
    click_control(&ui, "Pack and remove files…");
    // SAFETY: the engine reads the knob only while it runs, on one thread.
    unsafe { std::env::set_var("HATCHZIP_BATCH_ENTRIES", "1") };
    ui.invoke_pack_confirmed("Photos".into());
    let watched = folder.clone();
    wait_until("some files to be packed", move || {
        std::fs::read_dir(&watched).map_or(0, |d| d.count()) < 190
    });
    ui.invoke_pack_pause();
    let w = ui.as_weak();
    wait_until("the pack to pause", move || {
        pack_phase(&w.unwrap()) == PackPhase::Paused
    });
    unsafe { std::env::remove_var("HATCHZIP_BATCH_ENTRIES") };
    let left = contents(&folder);
    assert!(
        left.len() < pristine.len() && !left.is_empty(),
        "{}",
        left.len()
    );

    // Put the files back, pressed after another folder took the path: the
    // pack and both folders are left as they are.
    let moved = swap_folder(&folder);
    let (other, original) = (manifest(&folder), manifest(&moved));
    let kept_journal = std::fs::read(&journal).unwrap();
    click_control(&ui, "Put the files back");
    wait_for_notice(&ui, "the stale Put the files back to be refused");
    assert_eq!(
        ui.get_notice(),
        "That pack is no longer there, so nothing was put back."
    );
    assert!(
        manifest(&folder) == other,
        "the folder put there was changed"
    );
    assert!(
        manifest(&moved) == original,
        "the folder packed was changed"
    );
    assert_eq!(std::fs::read(&journal).unwrap(), kept_journal);
    unswap_folder(&folder, &moved);

    // Putting the files back started and stopped, as a closed window or a
    // crash leaves it: the folder opens on finishing it, and that brings
    // every file back.
    let stop = std::sync::atomic::AtomicBool::new(true);
    let stopped = hatchzip_core::pack::remove::restore(&archive, None, None, 0, &stop, &mut || {
        hatchzip_core::engine::Progress {
            on_bytes: Box::new(|_| {}),
            on_commit: Box::new(|_| {}),
        }
    })
    .unwrap();
    assert!(matches!(
        stopped,
        hatchzip_core::pack::remove::RestoreOutcome::Paused
    ));
    assert!(hatchzip_core::pack::remove::restoring(&archive));
    open(&ui);
    let view = ui.get_pack();
    assert!(view.restoring && !view.resuming, "{}", view.error);
    inside_window(&ui, "Finish putting the files back");
    shot(ui.window(), &format!("{tag}-pack-10-restore-interrupted"));
    click_control(&ui, "Finish putting the files back");
    let w = ui.as_weak();
    wait_until("the files to be put back", move || {
        matches!(
            pack_phase(&w.unwrap()),
            PackPhase::Restored | PackPhase::Failed
        )
    });
    assert_eq!(
        pack_phase(&ui),
        PackPhase::Restored,
        "{}",
        ui.get_pack().message
    );
    assert!(
        contents(&folder) == pristine,
        "a file did not come back as it was"
    );
    assert!(!archive.exists() && !journal.exists());
    ui.hide().unwrap();
}

fn inside_window(ui: &impl ComponentHandle, label: &str) -> ElementHandle {
    let _ = ui.window().take_snapshot().unwrap();
    let element = ElementHandle::find_by_accessible_label(ui, label)
        .next()
        .unwrap_or_else(|| panic!("missing control: {label}"));
    let p = element.absolute_position();
    let s = element.size();
    let window = ui.window().size().to_logical(ui.window().scale_factor());
    assert!(
        s.width > 0.0
            && s.height > 0.0
            && p.x >= 0.0
            && p.y >= 0.0
            && p.x + s.width <= window.width + 0.5
            && p.y + s.height <= window.height + 0.5,
        "{label}: position {p:?}, size {s:?}, window {window:?}"
    );
    element
}

/// Presses on the row, moves well past the drag threshold and releases.
fn drag_row(ui: &MainWindow, label: &str) {
    let row = inside_window(ui, label);
    let p = row.absolute_position();
    let s = row.size();
    let from = slint::LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0);
    let to = slint::LogicalPosition::new(from.x + 30.0, from.y);
    let window = ui.window();
    window.dispatch_event(WindowEvent::PointerMoved { position: from });
    window.dispatch_event(WindowEvent::PointerPressed {
        position: from,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerMoved { position: to });
    window.dispatch_event(WindowEvent::PointerReleased {
        position: to,
        button: PointerEventButton::Left,
    });
}

fn click_control(ui: &MainWindow, label: &str) {
    click_element(ui, inside_window(ui, label));
}

fn click_element(ui: &MainWindow, button: ElementHandle) {
    let p = button.absolute_position();
    let s = button.size();
    click_at(
        ui,
        slint::LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0),
    );
}

fn click_at(ui: &MainWindow, position: slint::LogicalPosition) {
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
}

fn scroll_plan(ui: &MainWindow, pane: &ElementHandle, delta: f32) {
    let p = pane.absolute_position();
    let s = pane.size();
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0),
    });
    pane.scroll(0.0, delta);
    let _ = ui.window().take_snapshot().unwrap();
}

fn minimum_layout_flow(scheme: ColorScheme, tag: &str) {
    let ui = MainWindow::new().unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.set_screen(Screen::Opened);
    ui.set_archive_name("sample.zip".into());
    ui.set_output("C:/Games/Northwind/destination".into());
    let plan = PlanView {
        ready: true,
        fits: true,
        free: "40 GB".into(),
        in_place: "2 GB".into(),
        normal: "8 GB".into(),
        keep: "2 GB".into(),
        after: "38 GB".into(),
        note_keep: true,
        ..Default::default()
    };
    ui.set_plan(plan.clone());
    let clicked = Rc::new(Cell::new(false));
    let tested = clicked.clone();
    ui.on_test(move || tested.set(true));
    ui.show().unwrap();
    for (size, width, height) in [("minimum", 640.0, 440.0), ("normal", 980.0, 660.0)] {
        ui.window().set_size(LogicalSize::new(width, height));
        ui.set_task(TaskView::default());
        ui.set_mode(Mode::Fresh);
        let blocked = "Insufficient disk space. Free another 3 GB to extract this archive.";
        ui.set_plan(PlanView {
            fits: false,
            free: "1 GB".into(),
            after: "0 B".into(),
            refusal: blocked.into(),
            ..plan.clone()
        });
        assert_eq!(
            inside_window(&ui, "Extract").accessible_enabled(),
            Some(false)
        );
        let pane = ElementHandle::find_by_element_id(&ui, "MainWindow::space-scroll")
            .next()
            .unwrap();
        let verdict = ElementHandle::find_by_accessible_label(&ui, blocked)
            .next()
            .expect("the space verdict should be visible without scrolling");
        let top = verdict.absolute_position().y;
        let bottom = top + verdict.size().height;
        let pane_top = pane.absolute_position().y;
        let pane_bottom = pane_top + pane.size().height;
        assert!(
            top >= pane_top - 0.5 && bottom <= pane_bottom + 0.5,
            "space verdict must be visible without scrolling at {size} size: \
             verdict {top}..{bottom}, pane {pane_top}..{pane_bottom}"
        );
        shot(ui.window(), &format!("{tag}-{size}-blocked"));
        ui.set_plan(plan.clone());
        for label in [
            "Test",
            "Extract",
            "Browse…",
            "Verify archive before extracting",
            "Remove the archive during extraction",
        ] {
            inside_window(&ui, label);
        }
        clicked.set(false);
        click_control(&ui, "Test");
        assert!(
            clicked.get(),
            "the visible Test button must receive a click"
        );
        shot(ui.window(), &format!("{tag}-{size}-opened"));

        // A longer plan must stay scrollable without displacing the actions.
        // The last note is the one to look for: only the visible part of a
        // scroll view is laid out, and after scrolling to the bottom the
        // notes above it can be out of view on some platforms.
        let last_note = "Without the copy or the snapshot that shares the archive's data, there \
                         would be enough space. Delete it, or extract to another drive.";
        ui.set_plan(PlanView {
            note_in_place: "500 MB".into(),
            note_keep: true,
            note_solid: true,
            note_other_drive: true,
            note_kept_whole: true,
            note_shared: "1.5 GB".into(),
            note_shared_bound: true,
            note_snapshot: "500 MB".into(),
            ..plan.clone()
        });
        inside_window(&ui, "Extract");
        scroll_plan(&ui, &pane, -10000.0);
        let note = ElementHandle::find_by_accessible_label(&ui, last_note)
            .next()
            .unwrap();
        shot(ui.window(), &format!("{tag}-{size}-long-plan"));
        assert!(
            note.absolute_position().y + note.size().height
                <= pane.absolute_position().y + pane.size().height + 0.5,
            "note {:?} {:?}; pane {:?} {:?}",
            note.absolute_position(),
            note.size(),
            pane.absolute_position(),
            pane.size()
        );
        inside_window(&ui, "Test");
        ui.set_plan(plan.clone());
        scroll_plan(&ui, &pane, 10000.0);
        for (mode, labels) in [
            (Mode::Resume, vec!["Resume extraction", "Restore archive"]),
            (Mode::Orphan, vec!["Finish"]),
        ] {
            ui.set_mode(mode);
            for label in labels {
                inside_window(&ui, label);
            }
        }
        ui.set_mode(Mode::Fresh);
        for (phase, label, can_retry, can_open_folder) in [
            (Phase::Working, "Pause", false, false),
            (Phase::Paused, "Resume", false, false),
            (Phase::Failed, "Retry", true, false),
            (Phase::NoSpace, "Check again", true, false),
            (Phase::Done, "Open folder", false, true),
        ] {
            ui.set_task(TaskView {
                phase,
                can_retry,
                can_open_folder,
                heading: "Extraction progress".into(),
                amounts: "1 GB of 2 GB".into(),
                rate: "100 MB/s".into(),
                archive_left: "1 GB remaining".into(),
                message: "Progress is saved; the extraction can be resumed.".into(),
                ..Default::default()
            });
            inside_window(&ui, label);
        }
    }
    ui.hide().unwrap();
}

#[cfg(feature = "rar")]
fn rar_volume_flow(scheme: ColorScheme, tag: &str) {
    use std::sync::atomic::AtomicBool;

    use hatchzip_core::engine::{Outcome, Progress, Run};
    use hatchzip_core::session::Output;

    let encrypted = scheme == ColorScheme::Dark;
    let source = tempfile::tempdir().unwrap();
    let first_choice = tempfile::tempdir().unwrap();
    let second_choice = tempfile::tempdir().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../cli/tests/fixtures/rar")
        .join(if encrypted { "rar5-hp-set" } else { "rar5" });
    let last_choice = if encrypted {
        "set.part3.rar"
    } else {
        "set.part4.rar"
    };
    let mut saved = Vec::new();
    let control = tempfile::tempdir().unwrap();
    let expected = control.path().join("expected");
    for item in std::fs::read_dir(fixture).unwrap() {
        let item = item.unwrap();
        let name = item.file_name();
        let dir = match name.to_str().unwrap() {
            "set.part2.rar" => first_choice.path(),
            name if name == last_choice => second_choice.path(),
            _ => source.path(),
        };
        let path = dir.join(&name);
        let contents = std::fs::read(item.path()).unwrap();
        std::fs::write(control.path().join(name), &contents).unwrap();
        std::fs::write(&path, &contents).unwrap();
        saved.push((path, contents));
    }
    let password = encrypted.then_some("secret");
    let (primary, paths) = session::locate(&control.path().join("set.part1.rar")).unwrap();
    let State::Fresh(job, out) = session::open(
        &primary,
        &paths,
        Output::Named(expected.clone()),
        None,
        true,
        password,
        &Default::default(),
    )
    .unwrap() else {
        panic!("expected a fresh control run");
    };
    let journal = session::begin(&job, &paths, out, true, None).unwrap();
    assert!(matches!(
        Run {
            job,
            journal,
            paths,
            stop: &AtomicBool::new(false),
            progress: Progress {
                on_bytes: Box::new(|_| {}),
                on_commit: Box::new(|_| {}),
            },
            keep_free: 0,
        }
        .execute()
        .unwrap(),
        Outcome::Finished(_)
    ));

    fn contents(path: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        fn visit(
            root: &Path,
            path: &Path,
            entries: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>,
        ) {
            for entry in std::fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(root, &path, entries);
                } else {
                    entries.insert(
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        std::fs::read(&path).unwrap(),
                    );
                }
            }
        }
        let mut entries = std::collections::BTreeMap::new();
        visit(path, path, &mut entries);
        entries
    }

    let expected = contents(&expected);
    let archive = source.path().join("set.part1.rar");
    let drops = Drops::default();
    let ui = main_window::build(None, &drops, seen_safety_note(), None).unwrap();
    ui.global::<Palette>().set_color_scheme(scheme);
    ui.window().set_size(LogicalSize::new(640.0, 440.0));

    let open = || {
        (drops.on_drop.borrow().as_ref().unwrap())(archive.clone());
        if encrypted {
            let weak = ui.as_weak();
            wait_until("the encrypted RAR password prompt", move || {
                weak.unwrap().get_password_shown()
            });
            ui.invoke_password_ok("secret".into(), false);
        }
    };
    main_window::answer_part_picker(|_| None);
    open();
    let weak = ui.as_weak();
    wait_until("the cancelled volume picker", move || {
        weak.unwrap().get_screen() == Screen::Error
    });
    assert!(ui.get_error_text().contains("set.part2.rar"));

    let second = first_choice.path().join("set.part2.rar");
    if !encrypted {
        let first_pick = second.clone();
        main_window::answer_part_picker(move |expected| {
            // The first pick is right. Give the same file for the next slot.
            assert!(expected.ends_with("set.part2.rar") || expected.ends_with(last_choice));
            Some(first_pick.clone())
        });
        open();
        let weak = ui.as_weak();
        wait_until("the wrong volume selection", move || {
            weak.unwrap().get_screen() == Screen::Error
        });
        assert!(ui.get_error_text().contains(last_choice));

        let wrong_folder = tempfile::tempdir().unwrap();
        let wrong_volume = wrong_folder.path().join(last_choice);
        std::fs::copy(&archive, &wrong_volume).unwrap();
        // A pick is kept only for an open that succeeds, so the right one
        // from before is asked for again.
        let wrong_asked = Rc::new(RefCell::new(Vec::new()));
        let seen = wrong_asked.clone();
        let first_pick = second.clone();
        main_window::answer_part_picker(move |expected| {
            let name = expected.file_name().unwrap().to_str().unwrap().to_string();
            let answer = if name == "set.part2.rar" {
                first_pick.clone()
            } else {
                wrong_volume.clone()
            };
            seen.borrow_mut().push(name);
            Some(answer)
        });
        open();
        let weak = ui.as_weak();
        wait_until("the misnumbered volume selection", move || {
            weak.unwrap().get_screen() == Screen::Error
        });
        assert!(
            ui.get_error_text().contains("found in position 4"),
            "{}",
            ui.get_error_text()
        );
        assert_eq!(*wrong_asked.borrow(), ["set.part2.rar", last_choice]);
    }
    let requests = Rc::new(RefCell::new(Vec::new()));
    let asked = requests.clone();
    let last = second_choice.path().join(last_choice);
    let selected = [second.clone(), last.clone()];
    main_window::answer_part_picker(move |expected| {
        let name = expected.file_name().unwrap().to_str().unwrap();
        asked.borrow_mut().push(name.to_string());
        match name {
            "set.part2.rar" => Some(second.clone()),
            name if name == last_choice => Some(last.clone()),
            _ => None,
        }
    });
    open();
    let weak = ui.as_weak();
    wait_until("the split RAR preview", move || {
        let ui = weak.unwrap();
        matches!(ui.get_screen(), Screen::Opened | Screen::Error) || ui.get_password_shown()
    });
    assert_eq!(ui.get_screen(), Screen::Opened, "{}", ui.get_error_text());
    assert!(
        !ui.get_password_shown(),
        "the volume picker should reuse the password"
    );
    // The earlier attempts failed, so none of their picks were kept.
    let expected_picks = vec!["set.part2.rar", last_choice];
    assert_eq!(*requests.borrow(), expected_picks);
    assert_eq!(ui.get_mode(), Mode::Fresh);
    assert!(ui.get_relocated_parts() && !ui.get_kept_only());
    assert!(
        ui.get_remove_archive(),
        "the ordinary extraction default stays enabled"
    );
    assert!(ui.get_summary().contains("entries"), "{}", ui.get_summary());
    assert!(ui.get_entries().iter().any(|row| row.path == "game"));
    let weak = ui.as_weak();
    wait_until("the in-place RAR space plan", move || {
        weak.unwrap().get_plan().ready
    });
    assert!(!ui.get_plan().keep_archive && ui.get_plan().fits);
    assert_ne!(ui.get_plan().in_place, "-");
    if encrypted {
        click_control(&ui, "Remove the archive during extraction");
        let weak = ui.as_weak();
        wait_until("the kept RAR space plan", move || {
            weak.unwrap().get_plan().keep_archive
        });
    }
    shot(ui.window(), &format!("{tag}-selected-rar"));

    click_control(&ui, "Test");
    let weak = ui.as_weak();
    wait_until("the split RAR test", move || {
        matches!(weak.unwrap().get_task().phase, Phase::Done | Phase::Failed)
    });
    assert_eq!(ui.get_task().phase, Phase::Done, "{:?}", ui.get_task());
    assert_eq!(
        requests.borrow().len(),
        expected_picks.len(),
        "Test should reuse the selected paths"
    );
    assert_eq!(
        std::fs::read_dir(source.path()).unwrap().count(),
        if encrypted { 1 } else { 5 }
    );
    ui.invoke_back();
    let output = PathBuf::from(ui.get_output().as_str());
    click_control(&ui, "Extract");
    let weak = ui.as_weak();
    wait_until("the split RAR extraction", move || {
        matches!(weak.unwrap().get_task().phase, Phase::Done | Phase::Failed)
    });
    assert_eq!(ui.get_task().phase, Phase::Done, "{:?}", ui.get_task());
    assert_eq!(contents(&output), expected);
    for (path, data) in &saved {
        if encrypted {
            assert_eq!(&std::fs::read(path).unwrap(), data, "{}", path.display());
        } else {
            assert!(!path.exists(), "{}", path.display());
            std::fs::write(path, data).unwrap();
        }
    }

    let (_, paths) = session::locate(&archive).unwrap();
    let resume_output = source.path().join("resume");
    let destination = Output::Named(resume_output.clone());
    let state = if encrypted {
        session::open_kept_volumes(
            &paths,
            &selected,
            destination,
            None,
            password,
            &Default::default(),
        )
    } else {
        session::open_in_place_volumes(
            &paths,
            &selected,
            destination,
            password,
            &Default::default(),
        )
    };
    let State::Fresh(job, output) = state.unwrap() else {
        panic!("expected a fresh RAR run");
    };
    let _journal = session::begin(&job, &paths, output, encrypted, None).unwrap();
    drop(job);
    ui.hide().unwrap();
    let moved = tempfile::tempdir().unwrap();
    let folder = moved.path().to_path_buf();
    for path in &selected {
        std::fs::rename(path, folder.join(path.file_name().unwrap())).unwrap();
    }
    main_window::answer_part_picker(move |expected| {
        assert!(expected.ends_with("set.part2.rar") || expected.ends_with(last_choice));
        Some(folder.join(expected.file_name().unwrap()))
    });
    let reopened = Drops::default();
    let ui = main_window::build(None, &reopened, Settings::default(), None).unwrap();
    (reopened.on_drop.borrow().as_ref().unwrap())(archive);
    if encrypted {
        let weak = ui.as_weak();
        wait_until("the RAR resume password prompt", move || {
            weak.unwrap().get_password_shown()
        });
        ui.invoke_password_ok("secret".into(), false);
    }
    let weak = ui.as_weak();
    wait_until("the split RAR resume plan", move || {
        let ui = weak.unwrap();
        ui.get_screen() == Screen::Error || (ui.get_mode() == Mode::Resume && ui.get_plan().ready)
    });
    assert_eq!(ui.get_screen(), Screen::Opened, "{}", ui.get_error_text());
    assert_eq!(ui.get_kept_run(), encrypted);
    assert!(ui.get_plan().fits);
    click_control(&ui, "Resume extraction");
    let weak = ui.as_weak();
    wait_until("the resumed RAR extraction", move || {
        matches!(weak.unwrap().get_task().phase, Phase::Done | Phase::Failed)
    });
    assert_eq!(ui.get_task().phase, Phase::Done, "{:?}", ui.get_task());
    assert_eq!(contents(&resume_output), expected);
    assert!(!paths.exists());
    assert_eq!(
        std::fs::read_dir(moved.path()).unwrap().count(),
        if encrypted { selected.len() } else { 0 }
    );
    for (path, data) in saved {
        if encrypted {
            let path = if selected.contains(&path) {
                moved.path().join(path.file_name().unwrap())
            } else {
                path
            };
            assert_eq!(std::fs::read(&path).unwrap(), data, "{}", path.display());
        } else {
            assert!(!path.exists(), "{}", path.display());
        }
    }
    ui.hide().unwrap();
    main_window::answer_part_picker(|_| None);
}

#[test]
fn windows_end_to_end() {
    let data = tempfile::tempdir().unwrap();
    // The records of the folders extractions and packs start in, kept away
    // from the profile of whoever runs this.
    // SAFETY: no other thread exists yet in this one-test binary.
    unsafe { std::env::set_var("HATCHZIP_STATE_DIR", data.path().join("state")) };
    // Saved passwords go to a folder, never the real keychain.
    // SAFETY: as above.
    unsafe { std::env::set_var("HATCHZIP_FAKE_KEYCHAIN", data.path().join("keychain")) };
    let linux = std::env::consts::OS == "linux";
    if linux {
        // SAFETY: no other thread exists yet in this one-test binary.
        unsafe {
            std::env::set_var("XDG_DATA_HOME", data.path());
            // The Thunar actions too, never the real user's.
            std::env::set_var("XDG_CONFIG_HOME", data.path().join("config"));
            std::env::set_var("XDG_CONFIG_DIRS", data.path().join("system-config"));
        }
    }
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: true,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    // The windows follow the system language, and these flows read English
    // labels. Slint registers its bundled catalogs with the first component,
    // so one has to exist before the language can be pinned.
    drop(MainWindow::new().unwrap());
    slint::select_bundled_translation("en").unwrap();

    for (scheme, tag) in [(ColorScheme::Light, "light"), (ColorScheme::Dark, "dark")] {
        minimum_layout_flow(scheme, tag);
        recovery_flow(scheme, tag);
        main_window_flow(scheme, tag);
        names_flow(scheme, tag);
        names_guards_flow();
        names_detected_pick_flow();
        names_refused_flow(scheme, tag);
        tree_accessibility_edges(scheme);
        entry_list_keys_flow(scheme);
        keep_flow(scheme, tag);
        selection_flow(scheme, tag);
        filter_flow(scheme, tag);
        task_window_flow(scheme, tag);
        reserve_offer_flow(scheme, tag);
        damaged_offer_flow(scheme, tag);
        replace_flow(scheme, tag);
        keep_task_flow(scheme, tag);
        export_flow(scheme, tag);
        queue_flow(scheme, tag);
        task_window_states(scheme, tag);
        password_flow(scheme, tag);
        give_back_flow(scheme, tag);
        give_back_on_screen_flow(scheme, tag);
        #[cfg(feature = "rar")]
        rar_volume_flow(scheme, tag);
        pack_flow(scheme, tag);
        if linux {
            shell_switch_flow(scheme, tag, data.path());
        }
    }
    close_flow();
    here_flow();
    keep_setting_flow();
    keep_both_setting_flow();
    nested_flow();
    nested_task_window_flow();
    support_line_flow();
    saved_password_flow(data.path());
}

/// Saved passwords on: a password typed with "Remember this password" is
/// saved only once it has opened the archive, and the next archive it
/// opens opens without a prompt. Turned off, the prompt is back.
fn saved_password_flow(data: &Path) {
    use hatchzip_core::saved::SavedPasswords;
    let saved = || SavedPasswords::system().unwrap().load().unwrap();
    assert_eq!(saved(), Vec::<String>::new());
    let on = Settings {
        saved_passwords: true,
        ..Settings::default()
    };
    let open = |dir: &Path, settings: Settings| {
        let archive = make_zip_with(dir, Some(PASSWORD));
        let drops = Drops::default();
        let ui = main_window::build(Some(archive), &drops, settings, None).unwrap();
        ui.window().set_size(LogicalSize::new(980.0, 660.0));
        ui
    };
    let opened = |ui: &MainWindow| {
        let w = ui.as_weak();
        wait_until("the archive to open", move || {
            let ui = w.unwrap();
            ui.get_screen() == Screen::Opened && ui.get_plan().ready
        });
    };

    let first = data.join("saved-first");
    std::fs::create_dir(&first).unwrap();
    let ui = open(&first, on.clone());
    let w = ui.as_weak();
    wait_until("the prompt", move || w.unwrap().get_password_shown());
    assert!(ui.get_password_can_remember());
    ui.show().unwrap();
    shot(ui.window(), "saved-11-password-remember");
    if std::env::var_os("HATCHZIP_GUI_SHOTS").is_some() {
        let palette = ui.global::<Palette>();
        let original = palette.get_color_scheme();
        palette.set_color_scheme(ColorScheme::Dark);
        shot(ui.window(), "saved-11-password-dark");
        palette.set_color_scheme(original);
    }
    ui.invoke_password_ok("not it".into(), true);
    let w = ui.as_weak();
    wait_until("the prompt to come back", move || {
        let ui = w.unwrap();
        ui.get_password_shown() && ui.get_password_wrong()
    });
    ui.invoke_password_ok(PASSWORD.into(), true);
    opened(&ui);
    ui.hide().unwrap();
    // The wrong guess was never saved.
    assert_eq!(saved(), [PASSWORD]);

    let second = data.join("saved-second");
    std::fs::create_dir(&second).unwrap();
    let ui = open(&second, on);
    opened(&ui);
    assert!(!ui.get_password_shown(), "asked despite the saved password");

    // Settings, Passwords: the count, and Add and Remove against the store.
    ui.invoke_open_settings();
    let settings = main_window::settings_window().unwrap();
    settings.set_section(3);
    assert!(settings.get_saved_passwords());
    let s = settings.as_weak();
    wait_until("the count", move || {
        let s = s.unwrap();
        !s.get_passwords_busy() && s.get_saved_count_known() && s.get_saved_count() == 1
    });
    settings.invoke_add_password("another".into());
    let s = settings.as_weak();
    wait_until("the second password", move || {
        let s = s.unwrap();
        s.get_password_notice() == PasswordNotice::Saved && s.get_saved_count() == 2
    });
    shot(settings.window(), "saved-13-settings-passwords");
    settings.invoke_remove_password("not saved".into());
    let s = settings.as_weak();
    wait_until("the refusal", move || {
        s.unwrap().get_password_notice() == PasswordNotice::NotSaved
    });
    settings.invoke_remove_password("another".into());
    let s = settings.as_weak();
    wait_until("the removal", move || {
        let s = s.unwrap();
        s.get_password_notice() == PasswordNotice::Removed && s.get_saved_count() == 1
    });
    assert_eq!(saved(), [PASSWORD]);
    settings.invoke_close_requested();
    ui.hide().unwrap();

    let third = data.join("saved-off");
    std::fs::create_dir(&third).unwrap();
    let ui = open(&third, Settings::default());
    let w = ui.as_weak();
    wait_until("the prompt", move || w.unwrap().get_password_shown());
    ui.invoke_password_cancel();
    ui.hide().unwrap();
    SavedPasswords::system().unwrap().clear().unwrap();
}

fn press(ui: &MainWindow, key: Key) {
    let text: slint::SharedString = key.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

/// What has the keyboard: the entry list, or the accessible name of the
/// control the focused item belongs to.
fn focused(ui: &MainWindow) -> String {
    // The opened screen's elements exist once it has been drawn, as on a
    // real display.
    let _ = ui.window().take_snapshot().unwrap();
    let inner = WindowInner::from_pub(ui.window());
    let mut item = inner.focus_item.borrow().upgrade();
    while let Some(i) = item {
        let ids = (0..i.element_count().unwrap_or(0))
            .filter_map(|n| i.element_type_names_and_ids(n))
            .flatten()
            .map(|(_, id)| id)
            .collect::<Vec<_>>();
        if ids.iter().any(|id| id.as_str() == "EntryList::scope") {
            return "entry list".into();
        }
        if i.is_accessible()
            && let Some(label) = i.accessible_string_property(AccessibleStringProperty::Label)
            && !label.is_empty()
        {
            return label.into();
        }
        item = i.parent_item(ParentItemTraversalMode::StopAtPopups);
    }
    "nothing".into()
}

/// The entry list driven by keys: Return opens the file under the cursor
/// through "Open from archive…" and does nothing on a folder, Escape
/// empties the selection, and Tab goes from the list to Extract and back.
fn entry_list_keys_flow(scheme: ColorScheme) {
    let dir = tempfile::tempdir().unwrap();
    let archive = make_zip(dir.path());
    let before = std::fs::read(&archive).unwrap();
    let ui = open_in_window(&archive);
    ui.global::<Palette>().set_color_scheme(scheme);
    // The single root opens by itself: Northwind, bin, data, README.txt.
    assert_eq!(
        row_names(&ui),
        [
            "Northwind",
            "Northwind/bin",
            "Northwind/data",
            "Northwind/README.txt"
        ]
    );
    assert_eq!(
        focused(&ui),
        "entry list",
        "the list has the keyboard on open"
    );
    let (opened, copies) = std::sync::mpsc::channel();
    main_window::watch_opened_entry(move |file| {
        opened.send((file.to_path_buf(), std::fs::read(file)?))?;
        Ok(())
    });

    // The cursor starts on the root folder, which can't be opened.
    let open_button = || ElementHandle::find_by_accessible_label(&ui, "Open from archive…").next();
    assert!(open_button().is_none());
    press(&ui, Key::Return);
    assert!(
        !ui.get_open_entry_preparing(),
        "Return on a folder is ignored"
    );
    assert_eq!(row_names(&ui).len(), 4, "nor does it fold the folder");
    assert_eq!(ui.get_selection_count(), 0);

    // Down to README.txt, a file: Return opens a temporary copy of it.
    for _ in 0..3 {
        press(&ui, Key::DownArrow);
    }
    assert_eq!(
        inside_window(&ui, "Northwind/README.txt").accessible_item_selected(),
        Some(true)
    );
    assert!(open_button().is_some());
    press(&ui, Key::Return);
    assert!(ui.get_open_entry_preparing());
    let w = ui.as_weak();
    wait_until("the copy opened with Return", move || {
        !w.unwrap().get_open_entry_preparing()
    });
    let (copy, data) = copies.try_recv().expect("Return opened the file");
    assert_eq!(copy.file_name().unwrap(), "README.txt");
    assert_eq!(data, b"Northwind demo build.\n");
    assert!(copies.try_recv().is_err(), "opened once");
    assert_eq!(std::fs::read(&archive).unwrap(), before);
    assert_eq!(focused(&ui), "entry list");

    // Escape empties the selection and leaves the cursor where it is.
    press(&ui, Key::Space);
    press(&ui, Key::UpArrow);
    press(&ui, Key::Space);
    assert_eq!(ui.get_selection_count(), 2);
    press(&ui, Key::Escape);
    assert_eq!(ui.get_selection_count(), 0, "Escape empties the selection");
    assert_eq!(
        inside_window(&ui, "Northwind/data").accessible_item_selected(),
        Some(true),
        "the cursor stays"
    );
    assert_eq!(ui.get_task().phase, Phase::Idle);

    // Tab goes from the list through the controls to Extract, and comes
    // back round to the list.
    let mut stops = Vec::new();
    loop {
        press(&ui, Key::Tab);
        let now = focused(&ui);
        if now == "entry list" {
            break;
        }
        assert!(
            stops.len() < 20,
            "Tab never came back to the list: {stops:?}"
        );
        stops.push(now);
    }
    // The cursor is on a folder, so there is no "Open from archive…".
    assert_eq!(
        stops,
        [
            "Browse…",
            "Reserved space",
            "Remove the archive during extraction",
            "Verify archive before extracting",
            "Extract",
            "Open archive…",
            "Test",
            "Filter by name",
            "Settings",
        ],
        "every Tab stop has a name, and Extract is one"
    );
    assert_eq!(ui.get_task().phase, Phase::Idle, "Tab presses nothing");
    assert_eq!(std::fs::read(&archive).unwrap(), before);
    ui.hide().unwrap();
}

/// Opens the sample in a new main window with `settings` and extracts it.
fn extract_in_main_window(settings: Settings) -> MainWindow {
    let dir = tempfile::tempdir().unwrap();
    let archive = make_zip(dir.path());
    let drops = Drops::default();
    let file = dir.path().join("config/settings.json");
    let ui = main_window::build(None, &drops, settings, Some(file)).unwrap();
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    (drops.on_drop.borrow().as_ref().unwrap())(archive.clone());
    let w = ui.as_weak();
    wait_until("the archive to open", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    });
    click_control(&ui, "Extract");
    let w = ui.as_weak();
    wait_until("the extraction", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert!(!archive.exists(), "the archive is gone once extracted");
    // The smallest size the done screen is checked at.
    ui.window().set_size(LogicalSize::new(640.0, 440.0));
    // The folder goes with `dir`; the window keeps showing the result.
    std::mem::forget(dir);
    ui
}

/// The support line under a finished extraction: never with the setting
/// off, shown once it is on, gone with Hide, and not shown again within 30
/// days. The sample frees far less than 5 GB, so the threshold is lowered
/// with the debug-only switch.
fn support_line_flow() {
    // The flow before it leaves the windows in Spanish.
    slint::select_bundled_translation("en").unwrap();
    // SAFETY: no run is going, so no other thread reads the environment.
    unsafe { std::env::set_var("HATCHZIP_SUPPORT_MIN", "1") };
    let state = PathBuf::from(std::env::var_os("HATCHZIP_STATE_DIR").unwrap());
    let record = state.join("support-shown");
    let _ = std::fs::remove_file(&record);
    let base = Settings {
        keep_free: 0,
        safety_note_shown: true,
        ..Settings::default()
    };

    let ui = extract_in_main_window(Settings {
        support_line: false,
        ..base.clone()
    });
    assert_eq!(ui.get_task().saved, "");
    assert!(!record.exists(), "a line that was off used up the 30 days");
    ui.hide().unwrap();

    let ui = extract_in_main_window(base.clone());
    assert_ne!(ui.get_task().saved, "", "the line is shown");
    assert!(record.exists());
    inside_window(&ui, "Support HatchZip");
    inside_window(&ui, "Open folder");
    for scheme in [ColorScheme::Light, ColorScheme::Dark] {
        ui.global::<Palette>().set_color_scheme(scheme);
        shot(ui.window(), &format!("support-line-{scheme:?}"));
    }
    click_control(&ui, "Hide");
    assert_eq!(ui.get_task().saved, "", "Hide takes the line away");
    ui.hide().unwrap();

    let ui = extract_in_main_window(base);
    assert_eq!(ui.get_task().saved, "", "shown again within 30 days");
    ui.hide().unwrap();
    // SAFETY: as above.
    unsafe { std::env::remove_var("HATCHZIP_SUPPORT_MIN") };
}

/// A ZIP written byte by byte, so each name goes in exactly as given and
/// without the UTF-8 flag, as Windows Explorer writes names in the system's
/// code page. Every entry is a stored file holding its own name.
fn legacy_zip(path: &Path, names: &[Vec<u8>]) {
    legacy_zip_padded(path, names, 0);
}

/// [`legacy_zip`], with `padding` zero bytes after each file's name, so
/// a run takes long enough to be paused.
fn legacy_zip_padded(path: &Path, names: &[Vec<u8>], padding: usize) {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for name in names {
        let mut data = name.clone();
        data.resize(name.len() + padding, 0);
        let offset = out.len() as u32;
        let mut fixed = Vec::new();
        fixed.extend_from_slice(&20u16.to_le_bytes()); // version needed
        fixed.extend_from_slice(&0u16.to_le_bytes()); // no UTF-8 flag
        fixed.extend_from_slice(&0u16.to_le_bytes()); // stored
        fixed.extend_from_slice(&0u16.to_le_bytes()); // time
        fixed.extend_from_slice(&0x21u16.to_le_bytes()); // 1980-01-01
        fixed.extend_from_slice(&crc32fast::hash(&data).to_le_bytes());
        fixed.extend_from_slice(&(data.len() as u32).to_le_bytes());
        fixed.extend_from_slice(&(data.len() as u32).to_le_bytes());
        fixed.extend_from_slice(&(name.len() as u16).to_le_bytes());
        fixed.extend_from_slice(&0u16.to_le_bytes()); // extra
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&fixed);
        out.extend_from_slice(name);
        out.extend_from_slice(&data);
        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&20u16.to_le_bytes()); // made by DOS
        central.extend_from_slice(&fixed);
        central.extend_from_slice(&[0; 6]); // comment, disk, internal
        central.extend_from_slice(&0x20u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }
    let start = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(names.len() as u16).to_le_bytes());
    out.extend_from_slice(&(names.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&start.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    std::fs::write(path, out).unwrap();
}

fn shift_jis(name: &str) -> Vec<u8> {
    encoding_rs::SHIFT_JIS.encode(name).0.into_owned()
}

fn row_names(ui: &MainWindow) -> Vec<String> {
    ui.get_entries()
        .iter()
        .map(|r| r.path.to_string())
        .collect()
}

/// Drops `archive` on a new window and waits for its contents and plan.
fn open_in_window(archive: &Path) -> MainWindow {
    let drops = Drops::default();
    let settings = Settings {
        keep_free: 0,
        safety_note_shown: true,
        ..Settings::default()
    };
    let ui = main_window::build(None, &drops, settings, None).unwrap();
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    (drops.on_drop.borrow().as_ref().unwrap())(archive.to_path_buf());
    let w = ui.as_weak();
    wait_until("the archive to open", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Error
            || (ui.get_screen() == Screen::Opened && ui.get_plan().ready)
    });
    assert_eq!(ui.get_screen(), Screen::Opened, "{}", ui.get_error_text());
    ui
}

/// Opens the encoding list and clicks `label` in it, as a person would.
fn pick_encoding(ui: &MainWindow, label: &str) {
    click_control(ui, "File name encoding");
    let start = Instant::now();
    wait_until("the list to open", move || {
        start.elapsed() > Duration::from_millis(100)
    });
    // The list is a popup drawn at its own place, so the click goes to the
    // entry where the popup puts it, not to its position in the layout.
    // Drawing lays the popup out first.
    ui.window().take_snapshot().unwrap();
    let entry = ElementHandle::find_by_accessible_label(ui, label)
        .next()
        .unwrap_or_else(|| panic!("no entry {label} in the list"));
    let clicked = Rc::new(Cell::new(false));
    let c = clicked.clone();
    slint::spawn_local(async move {
        entry.single_click(PointerEventButton::Left).await;
        c.set(true);
    })
    .unwrap();
    wait_until("the click", move || clicked.get());
}

/// The encoding a ZIP's names were read in, in the contents view: shown for
/// names without the UTF-8 flag only, changed to read the names again
/// before anything is extracted, used by the extraction, and fixed for an
/// extraction already under way.
fn names_flow(scheme: ColorScheme, tag: &str) {
    slint::select_bundled_translation("en").unwrap();
    // One label per encoding, in `NameEncoding::ALL`'s order, which is how
    // the window maps a row to an encoding. The match makes a new encoding
    // fail to build here until it has a label.
    {
        use hatchzip_core::archive::names::NameEncoding::{self, *};
        let label = |e: &NameEncoding| match e {
            Cp437 => "Western, DOS (CP437)",
            Cp932 => "Japanese (Shift JIS / CP932)",
            Gbk => "Chinese Simplified (GBK)",
            Big5 => "Chinese Traditional (Big5)",
            EucKr => "Korean (EUC-KR / CP949)",
            Cp866 => "Cyrillic, DOS (CP866)",
            Cp1251 => "Cyrillic, Windows (CP1251)",
            Cp857 => "Turkish, DOS (CP857)",
            Utf8 => "Unicode (UTF-8)",
        };
        let shown: Vec<String> = MainWindow::new()
            .unwrap()
            .get_name_encodings()
            .iter()
            .map(|s| s.to_string())
            .collect();
        let want: Vec<&str> = NameEncoding::ALL.iter().map(label).collect();
        assert_eq!(shown, want);
    }
    let dir = tempfile::tempdir().unwrap();

    // Detected as Japanese, and another encoding reads the names again.
    let japanese = dir.path().join("japanese.zip");
    legacy_zip(
        &japanese,
        &[shift_jis("日本語ファイル.txt"), shift_jis("説明書.txt")],
    );
    let ui = open_in_window(&japanese);
    ui.global::<Palette>().set_color_scheme(scheme);
    assert_eq!(ui.get_names_index(), 1);
    assert!(!ui.get_names_locked());
    let list = inside_window(&ui, "File name encoding");
    assert_eq!(
        list.accessible_value().as_deref(),
        Some("Japanese (Shift JIS / CP932)")
    );
    assert_eq!(list.accessible_enabled(), Some(true));
    assert!(row_names(&ui).contains(&"日本語ファイル.txt".to_string()));
    shot(ui.window(), &format!("{tag}-names-1-japanese"));

    // With the encoding picker still up, the missing amount's unit can
    // wrap to a third line. It must stay above the fade without scrolling.
    ui.window().set_size(LogicalSize::new(640.0, 440.0));
    let plan = ui.get_plan();
    ui.set_plan(PlanView {
        fits: false,
        short: "999.2 MB".into(),
        ..plan.clone()
    });
    for (language, extract) in [("sv", "Packa upp"), ("ru", "Извлечь")] {
        slint::select_bundled_translation(language).unwrap();
        assert_eq!(
            inside_window(&ui, extract).accessible_enabled(),
            Some(false)
        );
        let pane = ElementHandle::find_by_element_id(&ui, "MainWindow::space-scroll")
            .next()
            .unwrap();
        let verdict = ElementHandle::find_by_element_type_name(&ui, "SpaceVerdict")
            .next()
            .unwrap();
        let bottom = verdict.absolute_position().y + verdict.size().height;
        let fade =
            pane.absolute_position().y + pane.size().height - (pane.size().height / 6.0).min(36.0);
        assert!(
            bottom <= fade + 0.5,
            "{language}: verdict ends at {bottom}, fade starts at {fade}"
        );
        shot(ui.window(), &format!("{tag}-names-blocked-{language}"));
    }
    slint::select_bundled_translation("en").unwrap();
    ui.set_plan(plan);
    ui.window().set_size(LogicalSize::new(980.0, 660.0));

    pick_encoding(&ui, "Chinese Simplified (GBK)");
    let w = ui.as_weak();
    wait_until("the names read as GBK", move || {
        let ui = w.unwrap();
        !ui.get_notice().is_empty()
            || (ui.get_screen() == Screen::Opened
                && ui.get_names_index() == 2
                && ui.get_plan().ready)
    });
    assert_eq!(ui.get_notice(), "", "the names could not be read as GBK");
    let gbk = encoding_rs::GBK
        .decode_without_bom_handling(&shift_jis("日本語ファイル.txt"))
        .0
        .into_owned();
    assert!(row_names(&ui).contains(&gbk), "{:?}", row_names(&ui));
    shot(ui.window(), &format!("{tag}-names-2-gbk"));
    // The encoding row must leave room for Extract at the smallest size,
    // even when labels wrap or run right to left.
    ui.window().set_size(LogicalSize::new(640.0, 440.0));
    for (language, label, extract) in [
        ("en", "File name encoding", "Extract"),
        ("ru", "Кодировка имён файлов", "Извлечь"),
        ("ar", "ترميز أسماء الملفات", "استخراج"),
        ("hi", "फ़ाइल नामों की एन्कोडिंग", "एक्सट्रैक्ट करें"),
    ] {
        slint::select_bundled_translation(language).unwrap();
        inside_window(&ui, label);
        shot(ui.window(), &format!("{tag}-names-minimum-{language}"));
        inside_window(&ui, extract);
    }
    // With room for just one row, the next file must still be reachable.
    let rows = row_names(&ui);
    click_control(&ui, &rows[0]);
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::DownArrow.into(),
    });
    assert_eq!(
        inside_window(&ui, &rows[1]).accessible_item_selected(),
        Some(true)
    );
    shot(ui.window(), &format!("{tag}-names-minimum-scrolled"));
    slint::select_bundled_translation("en").unwrap();
    ui.hide().unwrap();

    // Too little to go on stays CP437; read as Japanese, the extraction
    // writes the names the tree shows.
    let one = dir.path().join("one.zip");
    legacy_zip(&one, &[b"\x82\xa0.txt".to_vec()]);
    let ui = open_in_window(&one);
    ui.global::<Palette>().set_color_scheme(scheme);
    assert_eq!(ui.get_names_index(), 0);
    assert_eq!(
        inside_window(&ui, "File name encoding")
            .accessible_value()
            .as_deref(),
        Some("Western, DOS (CP437)")
    );
    assert_eq!(row_names(&ui), ["éá.txt"]);
    shot(ui.window(), &format!("{tag}-names-3-cp437"));
    pick_encoding(&ui, "Japanese (Shift JIS / CP932)");
    let w = ui.as_weak();
    wait_until("the names read as Japanese", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_names_index() == 1 && ui.get_plan().ready
    });
    assert_eq!(row_names(&ui), ["あ.txt"]);
    // A run that keeps the archive, and Back: the archive is looked at
    // again with the encoding picked for it, not as detected.
    let out = dir.path().join("one");
    click_control(&ui, "Remove the archive during extraction");
    assert!(!ui.get_remove_archive());
    click_control(&ui, "Extract");
    let w = ui.as_weak();
    wait_until("the kept extraction", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert!(out.join("あ.txt").exists() && one.exists());
    ui.invoke_back();
    let w = ui.as_weak();
    wait_until("the archive to reopen", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    });
    assert_eq!(ui.get_names_index(), 1);
    assert_eq!(row_names(&ui), ["あ.txt"]);
    std::fs::remove_dir_all(&out).unwrap();
    click_control(&ui, "Remove the archive during extraction");
    assert!(ui.get_remove_archive());
    click_control(&ui, "Extract");
    let w = ui.as_weak();
    wait_until("the extraction", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    let written: Vec<String> = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(written, ["あ.txt"]);
    assert_eq!(std::fs::read(out.join("あ.txt")).unwrap(), b"\x82\xa0.txt");
    assert!(!one.exists());
    ui.hide().unwrap();

    // Read as Shift JIS, where a lone 0xFF or 0xFE is no character, two
    // names become the same U+FFFD name, which the engine refuses: the
    // tree and the list stay as they were, and a notice says why.
    let clash = dir.path().join("clash.zip");
    legacy_zip(&clash, &[b"\xff.txt".to_vec(), b"\xfe.txt".to_vec()]);
    let ui = open_in_window(&clash);
    let detected = ui.get_names_index();
    let rows = row_names(&ui);
    assert!(detected >= 0 && detected != 1, "{detected}");
    pick_encoding(&ui, "Japanese (Shift JIS / CP932)");
    let w = ui.as_weak();
    wait_until("the refused reading", move || {
        !w.unwrap().get_notice().is_empty()
    });
    assert_eq!(
        ui.get_notice(),
        "The file names can't be read in that encoding, so they are still shown as before."
    );
    // The engine's reason is under it.
    assert!(
        ui.get_notice_detail().contains("more than once"),
        "{}",
        ui.get_notice_detail()
    );
    assert_eq!(ui.get_names_index(), detected);
    assert_eq!(row_names(&ui), rows);
    assert_eq!(ui.get_screen(), Screen::Opened);
    let w = ui.as_weak();
    wait_until("the plan again", move || w.unwrap().get_plan().ready);
    // The refused pick is not the one used either: Extract selected… reads
    // the names as the tree shows them. Read as Shift JIS, the archive
    // would be refused again.
    let first = rows[0].clone();
    choose_row(&ui, &first);
    let clash_out = dir.path().join("clash-out");
    let answer = clash_out.clone();
    main_window::answer_folder_picker(move || Some(answer.clone()));
    ui.invoke_extract_selected();
    let w = ui.as_weak();
    wait_until("the extraction of the row", move || {
        matches!(w.unwrap().get_task().phase, Phase::Done | Phase::Failed)
    });
    assert_eq!(
        ui.get_task().phase,
        Phase::Done,
        "{}",
        ui.get_task().message
    );
    let written: Vec<String> = std::fs::read_dir(&clash_out)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(written, [first]);
    ui.hide().unwrap();

    // Names marked as UTF-8 say their encoding; there is nothing to pick.
    // The zip crate sets the flag for any name that isn't ASCII.
    let flagged = dir.path().join("flagged.zip");
    let mut w = zip::ZipWriter::new(std::fs::File::create(&flagged).unwrap());
    w.start_file(
        "日本語ファイル.txt",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    w.write_all(b"flagged").unwrap();
    w.finish().unwrap();
    let ui = open_in_window(&flagged);
    assert_eq!(row_names(&ui), ["日本語ファイル.txt"]);
    assert_eq!(ui.get_names_index(), -1);
    // Drawn, so the search sees the laid-out window.
    ui.window().take_snapshot().unwrap();
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "File name encoding")
            .next()
            .is_none()
    );
    ui.hide().unwrap();

    // An extraction begun as GBK goes on as GBK, though the names detect
    // as Japanese, and the list says why it can't change.
    let begun = dir.path().join("begun.zip");
    let raw = [shift_jis("日本語ファイル.txt"), shift_jis("説明書.txt")];
    legacy_zip(&begun, &raw);
    let mut as_gbk: Vec<String> = raw
        .iter()
        .map(|r| {
            encoding_rs::GBK
                .decode_without_bom_handling(r)
                .0
                .into_owned()
        })
        .collect();
    as_gbk.sort();
    let (primary, paths) = session::locate(&begun).unwrap();
    let reads = Default::default();
    let (State::Fresh(job, out), _) = session::open_encrypted_noting(
        &primary,
        &paths,
        session::Output::Default,
        None,
        true,
        None,
        Some(hatchzip_core::archive::names::NameEncoding::Gbk),
        session::Volumes::default(),
        &reads,
        |_| None,
        |_, _| {},
    )
    .unwrap() else {
        panic!("a new archive opens fresh");
    };
    session::begin(&job, &paths, out, false, None).unwrap();
    drop(job);
    let ui = open_in_window(&begun);
    ui.global::<Palette>().set_color_scheme(scheme);
    assert_eq!(ui.get_mode(), hatchzip_gui::Mode::Resume);
    assert_eq!(ui.get_names_index(), 2);
    assert!(ui.get_names_locked());
    assert_eq!(
        inside_window(&ui, "File name encoding").accessible_enabled(),
        Some(false)
    );
    inside_window(
        &ui,
        "This archive is partially extracted, so its names keep the encoding the extraction began with.",
    );
    let mut rows = row_names(&ui);
    rows.sort();
    assert_eq!(rows, as_gbk);
    shot(ui.window(), &format!("{tag}-names-4-resume"));
    ui.invoke_extract();
    let w = ui.as_weak();
    wait_until("the resumed extraction", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    let mut written: Vec<String> = std::fs::read_dir(dir.path().join("begun"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    written.sort();
    assert_eq!(written, as_gbk);
    ui.hide().unwrap();
}

/// A ZIP whose names, read as detected, can't all be files: the error
/// screen offers the encoding list at the reading that was refused, and
/// Retry opens the archive with another. The Japanese names are detected as
/// Shift JIS, where NEC's `87 54` and IBM's `FA 4A` are both `Ⅰ`, so two
/// names become the same and are refused. GBK reads them as two different
/// characters. Browsing the list, with the arrow keys too, keeps the error
/// screen and the list on it until Retry.
fn names_refused_flow(scheme: ColorScheme, tag: &str) {
    slint::select_bundled_translation("en").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("refused.zip");
    let (nec, ibm) = (b"\x87\x54.txt".to_vec(), b"\xfa\x4a.txt".to_vec());
    legacy_zip(
        &archive,
        &[
            shift_jis("日本語ファイル.txt"),
            shift_jis("説明書.txt"),
            nec.clone(),
            ibm.clone(),
        ],
    );
    let gbk = |raw: &[u8]| {
        encoding_rs::GBK
            .decode_without_bom_handling(raw)
            .0
            .into_owned()
    };
    let drops = Drops::default();
    let settings = Settings {
        keep_free: 0,
        safety_note_shown: true,
        ..Settings::default()
    };
    let ui = main_window::build(None, &drops, settings, None).unwrap();
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    ui.global::<Palette>().set_color_scheme(scheme);
    (drops.on_drop.borrow().as_ref().unwrap())(archive.clone());
    let w = ui.as_weak();
    wait_until("the refusal", move || {
        matches!(w.unwrap().get_screen(), Screen::Error | Screen::Opened)
    });
    assert_eq!(
        ui.get_screen(),
        Screen::Error,
        "read as {}: {:?}",
        ui.get_names_index(),
        row_names(&ui)
    );
    assert!(
        ui.get_error_text().contains("more than once"),
        "{}",
        ui.get_error_text()
    );
    // The list shows the reading the engine refused, which it says.
    assert_eq!(ui.get_names_index(), 1);
    let list = inside_window(&ui, "File name encoding");
    assert_eq!(
        list.accessible_value().as_deref(),
        Some("Japanese (Shift JIS / CP932)")
    );
    assert_eq!(list.accessible_enabled(), Some(true));
    shot(ui.window(), &format!("{tag}-names-refused-1-error"));

    // A pick from the list, then the arrow keys, only move the pick.
    let still_here = |ui: &MainWindow, index: i32| {
        let start = Instant::now();
        wait_until("a moment", move || {
            start.elapsed() > Duration::from_millis(100)
        });
        assert_eq!(ui.get_screen(), Screen::Error);
        assert_eq!(ui.get_names_index(), index);
        inside_window(ui, "File name encoding");
    };
    pick_encoding(&ui, "Korean (EUC-KR / CP949)");
    still_here(&ui, 4);
    for index in [3, 2] {
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::UpArrow.into(),
        });
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: Key::UpArrow.into(),
        });
        still_here(&ui, index);
    }
    assert_eq!(
        inside_window(&ui, "File name encoding")
            .accessible_value()
            .as_deref(),
        Some("Chinese Simplified (GBK)")
    );

    click_control(&ui, "Retry");
    let w = ui.as_weak();
    wait_until("the archive read as GBK", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    });
    assert_eq!(ui.get_names_index(), 2);
    let rows = row_names(&ui);
    assert_ne!(gbk(&nec), gbk(&ibm));
    assert!(
        rows.contains(&gbk(&nec)) && rows.contains(&gbk(&ibm)),
        "{rows:?}"
    );
    shot(ui.window(), &format!("{tag}-names-refused-2-opened"));

    // The extraction reads the names as picked.
    click_control(&ui, "Extract");
    let w = ui.as_weak();
    wait_until("the extraction", move || {
        matches!(w.unwrap().get_task().phase, Phase::Done | Phase::Failed)
    });
    assert_eq!(
        ui.get_task().phase,
        Phase::Done,
        "{}",
        ui.get_task().message
    );
    let out = dir.path().join("refused");
    assert_eq!(std::fs::read(out.join(gbk(&nec))).unwrap(), nec);
    assert_eq!(std::fs::read(out.join(gbk(&ibm))).unwrap(), ibm);
    assert!(!archive.exists());
    ui.hide().unwrap();
}

/// Presses Space on the row labelled `label`, which chooses it.
fn choose_row(ui: &MainWindow, label: &str) {
    click_control(ui, label);
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Space.into(),
    });
}

/// Picking the auto-detected encoding directly in the dropdown makes it
/// explicit, so valid UTF-8 names in that archive are decoded with it.
fn names_detected_pick_flow() {
    slint::select_bundled_translation("en").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("detected-gbk.zip");
    legacy_zip(
        &archive,
        &[
            b"\xd6\xd0\xce\xc4/b.txt".to_vec(),
            b"\xc4\xbf\xc2\xbc/a.txt".to_vec(),
        ],
    );
    let ui = open_in_window(&archive);
    assert_eq!(ui.get_names_index(), 2);
    let rows = row_names(&ui);
    assert!(rows.contains(&"Ŀ¼".to_string()), "{rows:?}");

    pick_encoding(&ui, "Chinese Simplified (GBK)");
    let w = ui.as_weak();
    wait_until("the names read explicitly as GBK", move || {
        let ui = w.unwrap();
        ui.get_plan().ready && row_names(&ui).contains(&"目录".to_string())
    });
    assert_eq!(ui.get_names_index(), 2);
    let rows = row_names(&ui);
    assert!(!rows.contains(&"Ŀ¼".to_string()), "{rows:?}");
    ui.hide().unwrap();
}

/// Starts reading the names again as the list's `index` entry, without
/// letting the event loop run, so the reading is still under way after.
fn start_reading(ui: &MainWindow, index: i32) {
    ui.set_names_index(index);
    ui.invoke_names_chosen(index);
}

/// While a pick's reading of the names is under way, nothing runs on the
/// tree's earlier reading: not Extract, Extract selected, a drag, nor a
/// plan a setting asks for. Once shown, Extract selected writes the
/// picked names. A folder answered after the names were read again under
/// it does nothing. Back after a paused run reads the names as its
/// journal says, not as picked.
fn names_guards_flow() {
    slint::select_bundled_translation("en").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let one = dir.path().join("one.zip");
    legacy_zip(&one, &[b"\x82\xa0.txt".to_vec()]);
    let before = std::fs::read(&one).unwrap();
    let ui = open_in_window(&one);
    assert_eq!(ui.get_names_index(), 0);
    choose_row(&ui, "éá.txt");
    assert_eq!(ui.get_selection_count(), 1);
    let dragged = Rc::new(RefCell::new(Vec::<Vec<String>>::new()));
    let d = dragged.clone();
    main_window::watch_drags(move |paths| d.borrow_mut().push(paths));
    ui.set_drag_out_available(true);
    let picked = dir.path().join("picked");
    let answer = picked.clone();
    main_window::answer_folder_picker(move || Some(answer.clone()));

    let (opened, preview) = std::sync::mpsc::channel();
    main_window::watch_opened_entry(move |file| {
        opened.send(file.to_path_buf())?;
        Ok(())
    });
    start_reading(&ui, 1);
    ui.invoke_open_entry(0);
    assert!(
        !ui.get_open_entry_preparing(),
        "no preview of the old names"
    );
    // One reading at a time: a second pick meanwhile is not taken, and the
    // list goes back to the one being read.
    start_reading(&ui, 2);
    assert_eq!(ui.get_names_index(), 1, "a second pick waits for the first");
    assert!(!ui.get_plan().ready, "Extract waits for the new reading");
    ui.invoke_keep_free_edited("1".into());
    assert!(
        !ui.get_plan().ready,
        "a setting asks for no plan of the old one"
    );
    assert_eq!(
        inside_window(&ui, "Extract selected…").accessible_enabled(),
        Some(false)
    );
    ui.invoke_extract();
    ui.invoke_extract_selected();
    ui.invoke_test();
    drag_row(&ui, "éá.txt");
    assert_eq!(ui.get_task().phase, Phase::Idle);
    assert!(dragged.borrow().is_empty(), "no drag of the old names");
    assert!(!picked.exists());
    let w = ui.as_weak();
    wait_until("the names read as Japanese", move || {
        let ui = w.unwrap();
        ui.get_plan().ready && row_names(&ui) == ["あ.txt"]
    });
    assert_eq!(ui.get_task().phase, Phase::Idle, "nothing ran meanwhile");
    assert_eq!(std::fs::read(&one).unwrap(), before);

    // Preview uses the same name as the tree. A second pick cannot
    // change that reading while the temporary copy is being prepared.
    click_control(&ui, "Open from archive…");
    assert!(ui.get_open_entry_preparing());
    start_reading(&ui, 0);
    assert_eq!(ui.get_names_index(), 1);
    let w = ui.as_weak();
    wait_until("the preview to finish", move || {
        !w.unwrap().get_open_entry_preparing()
    });
    let copy = preview.try_recv().unwrap();
    assert_eq!(copy.file_name().unwrap(), "あ.txt");
    assert_eq!(std::fs::read(&copy).unwrap(), b"\x82\xa0.txt");
    assert_eq!(std::fs::read(&one).unwrap(), before);

    // The folder comes back after the names were read again under the
    // rows it was asked for: nothing is extracted.
    choose_row(&ui, "あ.txt");
    let w = ui.as_weak();
    let answer = picked.clone();
    main_window::answer_folder_picker(move || {
        start_reading(&w.unwrap(), 0);
        let w = w.clone();
        wait_until("the names read as CP437", move || {
            let ui = w.unwrap();
            ui.get_plan().ready && row_names(&ui) == ["éá.txt"]
        });
        Some(answer.clone())
    });
    ui.invoke_extract_selected();
    assert_eq!(ui.get_task().phase, Phase::Idle);
    assert!(!picked.exists());

    assert!(copy.is_file(), "changing encoding keeps the open copy");

    // Read as Japanese again, Extract selected writes the Japanese name.
    let answer = picked.clone();
    main_window::answer_folder_picker(move || Some(answer.clone()));
    start_reading(&ui, 1);
    let w = ui.as_weak();
    wait_until("the names read as Japanese", move || {
        let ui = w.unwrap();
        ui.get_plan().ready && row_names(&ui) == ["あ.txt"]
    });
    // Back while another reading is under way looks at the archive again
    // with the pick the tree shows, Japanese, not the CP437 one being read.
    start_reading(&ui, 0);
    ui.invoke_back();
    let w = ui.as_weak();
    wait_until("the archive to reopen", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    });
    assert_eq!(ui.get_names_index(), 1, "reopened with the pick shown");
    assert_eq!(row_names(&ui), ["あ.txt"]);
    choose_row(&ui, "あ.txt");
    ui.invoke_extract_selected();
    let w = ui.as_weak();
    wait_until("the extraction of the selection", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert_eq!(
        std::fs::read(picked.join("あ.txt")).unwrap(),
        b"\x82\xa0.txt"
    );
    assert_eq!(std::fs::read(&one).unwrap(), before, "the archive is kept");
    ui.set_drag_out_available(false);
    ui.hide().unwrap();

    // A run begun as GBK pauses. The journal is changed to say CP932, as
    // a journal a pick doesn't match: Back reads the names as it says
    // instead of refusing the pick.
    let many = dir.path().join("many.zip");
    let raw: Vec<Vec<u8>> = (0..200)
        .map(|i| shift_jis(&format!("日本語ファイル{i:03}.txt")))
        .collect();
    legacy_zip_padded(&many, &raw, 256 * 1024);
    let ui = open_in_window(&many);
    assert_eq!(ui.get_names_index(), 1);
    start_reading(&ui, 2);
    let w = ui.as_weak();
    wait_until("the names read as GBK", move || {
        let ui = w.unwrap();
        ui.get_plan().ready && ui.get_names_index() == 2
    });
    // SAFETY: no run is going, so no other thread reads the environment.
    unsafe { std::env::set_var("HATCHZIP_BATCH_ENTRIES", "1") };
    ui.invoke_extract();
    // A pause is taken once the run is writing, one entry a batch.
    let w = ui.as_weak();
    wait_until("the run to write", move || {
        matches!(w.unwrap().get_task().phase, Phase::Working | Phase::Done)
    });
    ui.invoke_pause();
    let w = ui.as_weak();
    wait_until("the pause", move || {
        matches!(w.unwrap().get_task().phase, Phase::Paused | Phase::Done)
    });
    // SAFETY: as above, the run has stopped.
    unsafe { std::env::remove_var("HATCHZIP_BATCH_ENTRIES") };
    assert_eq!(ui.get_task().phase, Phase::Paused);
    assert!(ui.get_recent().row_data(0).unwrap().stopped);
    let journal = session::locate(&many).unwrap().1.journal;
    let text = std::fs::read_to_string(&journal).unwrap();
    assert!(text.contains(r#""names":"gbk""#), "{text}");
    std::fs::write(
        &journal,
        text.replace(r#""names":"gbk""#, r#""names":"cp932""#),
    )
    .unwrap();
    ui.invoke_back();
    let w = ui.as_weak();
    wait_until("the half-extracted archive", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Error
            || (ui.get_screen() == Screen::Opened && ui.get_plan().ready)
    });
    assert_eq!(ui.get_screen(), Screen::Opened, "{}", ui.get_error_text());
    assert_eq!(ui.get_mode(), hatchzip_gui::Mode::Resume);
    assert_eq!(ui.get_names_index(), 1);
    assert!(ui.get_names_locked());
    ui.hide().unwrap();

    // Continue in a new window must read the journal and present the
    // resume plan. Choosing a recent run must never start extraction.
    let file = dir.path().join("settings.json");
    main_window::current_settings()
        .unwrap()
        .save_to(&Settings::default(), &file)
        .unwrap();
    let settings = Settings::load_from(&file);
    let ui = main_window::build(None, &Drops::default(), settings.clone(), None).unwrap();
    assert!(ui.get_recent().row_data(0).unwrap().can_continue);
    ui.invoke_choose_recent(0);
    let w = ui.as_weak();
    wait_until("the recent archive to reopen", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    });
    assert_eq!(ui.get_mode(), Mode::Resume);
    assert_eq!(ui.get_task().phase, Phase::Idle);
    ui.invoke_clear_recent();
    assert!(journal.is_file());
    ui.hide().unwrap();

    // Swap in a different file with the same size and timestamp after
    // showing Continue. A stale click must neither open it nor use its journal.
    let ui = main_window::build(None, &Drops::default(), settings.clone(), None).unwrap();
    assert!(ui.get_recent().row_data(0).unwrap().can_continue);
    let meta = many.metadata().unwrap();
    std::fs::rename(&many, dir.path().join("original.zip")).unwrap();
    let replacement = std::fs::File::create_new(&many).unwrap();
    replacement.set_len(meta.len()).unwrap();
    replacement.set_modified(meta.modified().unwrap()).unwrap();
    drop(replacement);
    ui.invoke_choose_recent(0);
    assert_eq!(ui.get_screen(), Screen::Empty);
    assert_eq!(ui.get_notice(), "This run is no longer available.");
    assert!(!ui.get_recent().row_data(0).unwrap().can_continue);
    assert!(journal.is_file());
    ui.hide().unwrap();

    let ui = main_window::build(None, &Drops::default(), settings, None).unwrap();
    assert!(!ui.get_recent().row_data(0).unwrap().can_continue);
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Continue")
            .next()
            .is_none()
    );
    ui.hide().unwrap();

    // A reading that fails for another reason than the names says that
    // reason: here the archive was replaced by one with another password,
    // and the prompt for it is cancelled.
    let locked = dir.path().join("locked.zip");
    encrypted_legacy_zip(&locked, PASSWORD);
    let drops = Drops::default();
    let ui = main_window::build(None, &drops, Settings::default(), None).unwrap();
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    (drops.on_drop.borrow().as_ref().unwrap())(locked.clone());
    let w = ui.as_weak();
    wait_until("the prompt", move || w.unwrap().get_password_shown());
    ui.invoke_password_ok(PASSWORD.into(), false);
    let w = ui.as_weak();
    wait_until("the archive to open", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    });
    assert_eq!(ui.get_names_index(), 0);
    let rows = row_names(&ui);
    encrypted_legacy_zip(&locked, OTHER_PASSWORD);
    start_reading(&ui, 1);
    let w = ui.as_weak();
    wait_until("the prompt again", move || w.unwrap().get_password_shown());
    ui.invoke_password_cancel();
    let w = ui.as_weak();
    wait_until("the notice", move || !w.unwrap().get_notice().is_empty());
    assert_ne!(
        ui.get_notice(),
        "The file names can't be read in that encoding, so they are still shown as before."
    );
    assert!(
        ui.get_notice().to_lowercase().contains("password"),
        "{}",
        ui.get_notice()
    );
    assert_eq!(
        ui.get_notice_detail(),
        "",
        "the reason is the notice itself"
    );
    assert_eq!(ui.get_names_index(), 0);
    assert_eq!(row_names(&ui), rows);
    ui.hide().unwrap();
}

/// An AES-encrypted ZIP of one file named `あ.txt` in CP932, without the
/// UTF-8 flag. The zip crate flags any name that isn't ASCII, so the file
/// is written under a placeholder of the same length, which is then
/// replaced in the local and central headers.
fn encrypted_legacy_zip(path: &Path, password: &str) {
    let placeholder = b"ab.txt";
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default()
        .with_aes_encryption(zip::AesMode::Aes256, password);
    w.start_file(std::str::from_utf8(placeholder).unwrap(), opts)
        .unwrap();
    w.write_all(b"locked").unwrap();
    let mut bytes = w.finish().unwrap().into_inner();
    let mut found = 0;
    let mut at = 0;
    while let Some(i) = bytes[at..]
        .windows(placeholder.len())
        .position(|win| win == placeholder)
    {
        bytes[at + i..at + i + placeholder.len()].copy_from_slice(b"\x82\xa0.txt");
        at += i + placeholder.len();
        found += 1;
    }
    assert_eq!(found, 2, "the name is in the local and the central header");
    std::fs::write(path, bytes).unwrap();
}
