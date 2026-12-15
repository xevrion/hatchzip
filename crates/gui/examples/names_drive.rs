//! Drives the main window's contents view for a ZIP whose names have no
//! UTF-8 flag, without a display, for `.claude/skills/verify`
//! (`hatchzip-ctl drive gui-name-encoding`):
//!
//! ```sh
//! cargo run -p hatchzip-gui --example names_drive -- <archive> <shots> [encoding|-] [folder]
//! ```
//!
//! Drops the archive on the window and saves the opened contents view as
//! `<shots>/<stem>-opened.png`. With an encoding, as the list labels it
//! ("Japanese (Shift JIS / CP932)"), it opens the "File name encoding" list,
//! clicks that entry, waits for the names to be read again and saves
//! `<stem>-picked.png`; `-` picks none. Then it presses Extract and waits
//! for the end. With a folder, it instead drags the first row out, with the
//! drag watched rather than handed to the system, chooses that row and
//! extracts it into the folder with Extract selected….
//! Prints one JSON line: the encoding the list showed when opened (`null`
//! when there was no list), the one after the pick, the tree's top rows
//! before and after, the paths a drag would extract, and the run's last
//! phase. Exits 0 only when the extraction finished.
//!
//! The reserve is 0 so a small scratch disk is not refused, and no settings
//! file is read or written.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use hatchzip_gui::backend::Drops;
use hatchzip_gui::settings::Settings;
use hatchzip_gui::{MainWindow, Phase, Screen, main_window};
use i_slint_backend_testing::{ElementHandle, TestingBackend, TestingBackendOptions};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalSize, Model, Timer, TimerMode};

const LIST: &str = "File name encoding";

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(archive), Some(shots)) = (
        args.next().map(PathBuf::from),
        args.next().map(PathBuf::from),
    ) else {
        eprintln!("usage: names_drive <archive> <shots> [encoding]");
        return ExitCode::from(2);
    };
    let pick = args
        .next()
        .map(|a| a.to_string_lossy().into_owned())
        .filter(|a| a != "-");
    let selected = args.next().map(PathBuf::from);
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: true,
        renderer_name: Some("software".into()),
    })))
    .expect("installing the testing backend");
    drop(MainWindow::new().expect("creating a window"));
    slint::select_bundled_translation("en").expect("selecting English");

    let drops = Drops::default();
    let settings = Settings {
        keep_free: 0,
        safety_note_shown: true,
        ..Settings::default()
    };
    let ui = main_window::build(None, &drops, settings, None).expect("building the main window");
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    let Some(stem) = archive
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
    else {
        eprintln!("usage: names_drive <archive> <shots> [encoding]");
        return ExitCode::from(2);
    };
    (drops
        .on_drop
        .borrow()
        .as_ref()
        .expect("the window takes drops"))(archive.clone());
    let w = ui.as_weak();
    let mut report = Report::default();
    if !wait_until(Duration::from_secs(60), move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    }) {
        return report.print(&ui, "the archive never opened");
    }
    report.detected = shown(&ui);
    report.before = rows(&ui);
    shot(&ui, &shots.join(format!("{stem}-opened.png")));
    if let Some(label) = &pick {
        if report.detected.is_none() {
            return report.print(&ui, "no encoding list to pick from");
        }
        click(&ui, LIST);
        let start = Instant::now();
        wait_until(Duration::from_secs(1), move || {
            start.elapsed() > Duration::from_millis(100)
        });
        // The list is a popup drawn at its own place, so the click goes to
        // the entry where the popup puts it.
        draw(&ui);
        let Some(entry) = ElementHandle::find_by_accessible_label(&ui, label).next() else {
            return report.print(&ui, "no such entry in the list");
        };
        let clicked = Rc::new(Cell::new(false));
        let c = clicked.clone();
        slint::spawn_local(async move {
            entry.single_click(PointerEventButton::Left).await;
            c.set(true);
        })
        .expect("clicking the entry");
        wait_until(Duration::from_secs(5), move || clicked.get());
        let (w, want) = (ui.as_weak(), label.clone());
        if !wait_until(Duration::from_secs(60), move || {
            let ui = w.unwrap();
            ui.get_screen() == Screen::Opened
                && ui.get_plan().ready
                && shown(&ui).as_deref() == Some(want.as_str())
        }) {
            return report.print(&ui, "the names were not read again");
        }
        shot(&ui, &shots.join(format!("{stem}-picked.png")));
    }
    report.picked = shown(&ui);
    report.after = rows(&ui);
    if let Some(folder) = selected {
        let Some(first) = report.after.first().cloned() else {
            return report.print(&ui, "no row to choose");
        };
        let dragged = Rc::new(std::cell::RefCell::new(Vec::new()));
        let d = dragged.clone();
        main_window::watch_drags(move |paths| d.borrow_mut().extend(paths));
        ui.set_drag_out_available(true);
        drag(&ui, &first);
        let w = ui.as_weak();
        wait_until(Duration::from_secs(5), move || {
            w.unwrap().get_drag_row() < 0
        });
        report.dragged = dragged.borrow().clone();
        ui.set_drag_out_available(false);
        click(&ui, &first);
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: slint::platform::Key::Space.into(),
        });
        main_window::answer_folder_picker(move || Some(folder.clone()));
        click(&ui, "Extract selected…");
    } else {
        click(&ui, "Extract");
    }
    let w = ui.as_weak();
    wait_until(Duration::from_secs(300), move || {
        matches!(
            w.unwrap().get_task().phase,
            Phase::Done | Phase::Failed | Phase::NoSpace
        )
    });
    report.print(&ui, "")
}

#[derive(Default)]
struct Report {
    detected: Option<String>,
    picked: Option<String>,
    before: Vec<String>,
    after: Vec<String>,
    dragged: Vec<String>,
}

impl Report {
    fn print(&self, ui: &MainWindow, problem: &str) -> ExitCode {
        let task = ui.get_task();
        let line = format!(
            "{{\"detected\":{},\"picked\":{},\"before\":{},\"after\":{},\"dragged\":{},\"phase\":{},\"message\":{},\"problem\":{}}}",
            opt(&self.detected),
            opt(&self.picked),
            list(&self.before),
            list(&self.after),
            list(&self.dragged),
            json(&format!("{:?}", task.phase)),
            json(&task.message),
            json(problem),
        );
        println!("{line}");
        if problem.is_empty() && task.phase == Phase::Done {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }
}

/// What the encoding list shows, or `None` when there is no list.
fn shown(ui: &MainWindow) -> Option<String> {
    draw(ui);
    ElementHandle::find_by_accessible_label(ui, LIST)
        .next()
        .and_then(|e| e.accessible_value())
        .map(|v| v.to_string())
}

fn rows(ui: &MainWindow) -> Vec<String> {
    ui.get_entries()
        .iter()
        .map(|r| r.path.to_string())
        .collect()
}

fn opt(s: &Option<String>) -> String {
    s.as_deref().map_or_else(|| "null".into(), json)
}

fn list(items: &[String]) -> String {
    let inner: Vec<String> = items.iter().map(|s| json(s)).collect();
    format!("[{}]", inner.join(","))
}

fn json(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Saves the window as a PNG, after state changes have finished animating.
fn shot(ui: &MainWindow, path: &Path) {
    let start = Instant::now();
    wait_until(Duration::from_secs(1), move || {
        start.elapsed() > Duration::from_millis(400)
    });
    let image = ui.window().take_snapshot().expect("rendering a snapshot");
    let file = std::io::BufWriter::new(std::fs::File::create(path).expect("creating the PNG"));
    let mut png = png::Encoder::new(file, image.width(), image.height());
    png.set_color(png::ColorType::Rgba);
    png.set_depth(png::BitDepth::Eight);
    png.write_header()
        .and_then(|mut w| w.write_image_data(image.as_bytes()))
        .expect("writing the PNG");
}

fn wait_until(limit: Duration, done: impl Fn() -> bool + 'static) -> bool {
    let ok = Rc::new(Cell::new(false));
    let start = Instant::now();
    let timer = Timer::default();
    let o = ok.clone();
    timer.start(TimerMode::Repeated, Duration::from_millis(5), move || {
        let finished = done();
        if finished || start.elapsed() > limit {
            o.set(finished);
            slint::quit_event_loop().expect("stopping the event loop");
        }
    });
    while !ok.get() && start.elapsed() <= limit {
        slint::run_event_loop().expect("running the event loop");
    }
    ok.get()
}

/// Clicks the middle of the control with this accessible label.
fn click(ui: &MainWindow, label: &str) {
    draw(ui);
    let Some(element) = ElementHandle::find_by_accessible_label(ui, label).next() else {
        panic!("no control labelled {label:?}");
    };
    let p = element.absolute_position();
    let s = element.size();
    let position = slint::LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0);
    let window = ui.window();
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    draw(ui);
}

/// Presses on the row labelled `label`, moves well past the drag threshold
/// and releases, as a drag out of the tree starts.
fn drag(ui: &MainWindow, label: &str) {
    draw(ui);
    let Some(row) = ElementHandle::find_by_accessible_label(ui, label).next() else {
        panic!("no row labelled {label:?}");
    };
    let (p, s) = (row.absolute_position(), row.size());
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

/// Draws the window, which lays it out, popups included, so a search by
/// label finds what a person would see.
fn draw(ui: &MainWindow) {
    ui.window().take_snapshot().expect("drawing the window");
}
