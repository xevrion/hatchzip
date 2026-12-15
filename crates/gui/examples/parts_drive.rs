//! Drives the main window on a split archive whose later parts are in
//! another folder, without a display, for `.claude/skills/verify`
//! (`hatchzip-ctl drive gui-split-parts`):
//!
//! ```sh
//! cargo run -p hatchzip-gui --example parts_drive -- <first part> <folder|-> open|extract <shot.png>
//! ```
//!
//! The window opens the first part as a drop would. When it asks for a
//! part, the answer is the file of that name in `<folder>`, or a cancelled
//! prompt for `-`. `open` stops once the archive is open or refused;
//! `extract` then presses Extract, or Resume extraction for a run that
//! stopped, and waits for it to end. Prints the screen's last state as one
//! JSON line, saves it as a PNG, and exits 0 whenever it got that far. The
//! debug build's `HATCHZIP_CRASH_AT` aborts the process partway instead,
//! which is how the helper interrupts a run.
//!
//! The reserve is 0 so a small scratch disk is not refused, and no settings
//! file is read or written.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use hatchzip_gui::backend::Drops;
use hatchzip_gui::settings::Settings;
use hatchzip_gui::{MainWindow, Mode, Phase, Screen, main_window};
use i_slint_backend_testing::{ElementHandle, TestingBackend, TestingBackendOptions};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalSize, Timer, TimerMode};

const USAGE: &str = "usage: parts_drive <first part> <folder|-> open|extract <shot.png>";

fn main() -> ExitCode {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [first, answer, action, shot] = args.as_slice() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let extract = match action.to_str() {
        Some("open") => false,
        Some("extract") => true,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let folder = (answer.as_os_str() != "-").then(|| answer.clone());
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: true,
        renderer_name: Some("software".into()),
    })))
    .expect("installing the testing backend");
    drop(MainWindow::new().expect("creating a window"));
    slint::select_bundled_translation("en").expect("selecting English");

    let asked = Rc::new(RefCell::new(Vec::<String>::new()));
    let seen = asked.clone();
    main_window::answer_part_picker(move |expected| {
        let name = expected.file_name()?;
        seen.borrow_mut().push(name.to_string_lossy().into_owned());
        folder
            .as_ref()
            .map(|f| f.join(name))
            .filter(|p| p.is_file())
    });
    let drops = Drops::default();
    let settings = Settings {
        keep_free: 0,
        safety_note_shown: true,
        ..Settings::default()
    };
    let ui = main_window::build(None, &drops, settings, None).expect("building the main window");
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    (drops
        .on_drop
        .borrow()
        .as_ref()
        .expect("the window takes drops"))(first.clone());
    let w = ui.as_weak();
    let opened = wait_until(Duration::from_secs(120), move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Error
            || (ui.get_screen() == Screen::Opened && ui.get_plan().ready)
    });
    if !opened {
        return report(&ui, &asked.borrow(), shot, "the archive never opened");
    }
    // What the person saw before pressing anything.
    let plan = ui.get_plan();
    let mode = format!("{:?}", ui.get_mode());
    let mut problem = "";
    if extract && ui.get_screen() == Screen::Opened {
        click(
            &ui,
            if ui.get_mode() == Mode::Resume {
                "Resume extraction"
            } else {
                "Extract"
            },
        );
        let w = ui.as_weak();
        if !wait_until(Duration::from_secs(300), move || {
            matches!(w.unwrap().get_task().phase, Phase::Done | Phase::Failed)
        }) {
            problem = "the extraction never ended";
        }
    }
    let extra = format!(
        "\"opened_mode\":{},\"plan_needed\":{},\"plan_in_place\":{},\"plan_normal\":{},\"plan_fits\":{},",
        json(&mode),
        json(&plan.needed),
        json(&plan.in_place),
        json(&plan.normal),
        plan.fits,
    );
    report_with(&ui, &asked.borrow(), shot, problem, &extra)
}

fn report(ui: &MainWindow, asked: &[String], shot: &Path, problem: &str) -> ExitCode {
    report_with(ui, asked, shot, problem, "")
}

/// Prints the screen's state as one JSON line and saves it as a PNG.
fn report_with(
    ui: &MainWindow,
    asked: &[String],
    shot: &Path,
    problem: &str,
    extra: &str,
) -> ExitCode {
    save_shot(ui, shot);
    let task = ui.get_task();
    let asked = asked.iter().map(|a| json(a)).collect::<Vec<_>>().join(",");
    println!(
        "{{{extra}\"screen\":{},\"asked\":[{asked}],\"error\":{},\"error_detail\":{},\"relocated_parts\":{},\"output\":{},\"phase\":{},\"message\":{},\"reason\":{},\"problem\":{}}}",
        json(&format!("{:?}", ui.get_screen())),
        json(&ui.get_error_text()),
        json(&ui.get_error_detail()),
        ui.get_relocated_parts(),
        json(&ui.get_output()),
        json(&format!("{:?}", task.phase)),
        json(&task.message),
        json(&task.reason),
        json(problem),
    );
    if problem.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn save_shot(ui: &MainWindow, path: &Path) {
    let image = ui.window().take_snapshot().expect("rendering a snapshot");
    let file = std::io::BufWriter::new(std::fs::File::create(path).expect("creating the PNG"));
    let mut png = png::Encoder::new(file, image.width(), image.height());
    png.set_color(png::ColorType::Rgba);
    png.set_depth(png::BitDepth::Eight);
    png.write_header()
        .and_then(|mut w| w.write_image_data(image.as_bytes()))
        .expect("writing the PNG");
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

fn wait_until(limit: Duration, done: impl Fn() -> bool + 'static) -> bool {
    let ok = Rc::new(Cell::new(false));
    let start = Instant::now();
    let timer = Timer::default();
    let o = ok.clone();
    timer.start(TimerMode::Repeated, Duration::from_millis(5), move || {
        if done() {
            o.set(true);
            slint::quit_event_loop().expect("quitting the event loop");
        } else if start.elapsed() > limit {
            slint::quit_event_loop().expect("quitting the event loop");
        }
    });
    while !ok.get() && start.elapsed() <= limit {
        slint::run_event_loop().expect("running the event loop");
    }
    ok.get()
}

/// Clicks the middle of the control with this accessible label.
fn click(ui: &MainWindow, label: &str) {
    ui.window().take_snapshot().expect("rendering the window");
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
    ui.window().take_snapshot().expect("rendering the window");
}
