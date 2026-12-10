//! Drives the main window's Pack screen without a display, as a person
//! would, for `.claude/skills/verify` (`hatchzip-ctl drive gui-pack-resume`):
//!
//! ```sh
//! cargo run -p hatchzip-gui --example pack_drive -- <folder> remove
//! cargo run -p hatchzip-gui --example pack_drive -- <folder> continue
//! ```
//!
//! `remove` drops the folder on the window, ticks "Remove files from the
//! folder as they are packed", presses the button, types the folder's name
//! into the prompt and waits for the pack to end. `continue` drops the
//! folder again, expects the screen of an interrupted pack and presses
//! "Continue packing". Each prints the screen's last state as one JSON line
//! and exits 0 only when the pack finished. With the debug build's
//! `HATCHZIP_CRASH_AT`, the engine aborts the process partway instead,
//! which is how the helper interrupts a run.
//!
//! The reserve is 0 so a small scratch disk is not refused, and no settings
//! file is read or written.

use std::cell::Cell;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use hatchzip_gui::backend::Drops;
use hatchzip_gui::settings::Settings;
use hatchzip_gui::{MainWindow, PackPhase, main_window};
use i_slint_backend_testing::{ElementHandle, TestingBackend, TestingBackendOptions};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalSize, Timer, TimerMode};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(folder), Some(mode)) = (args.next().map(PathBuf::from), args.next()) else {
        eprintln!("usage: pack_drive <folder> remove|continue");
        return ExitCode::from(2);
    };
    let removing = match mode.to_str() {
        Some("remove") => true,
        Some("continue") => false,
        _ => {
            eprintln!("usage: pack_drive <folder> remove|continue");
            return ExitCode::from(2);
        }
    };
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
        ..Settings::default()
    };
    let ui = main_window::build(None, &drops, settings, None).expect("building the main window");
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    (drops
        .on_drop
        .borrow()
        .as_ref()
        .expect("the window takes drops"))(folder.clone());
    let w = ui.as_weak();
    if !wait_until(Duration::from_secs(60), move || {
        w.unwrap().get_pack().phase == PackPhase::Idle
    }) {
        return report(&ui, "the plan never came");
    }
    let view = ui.get_pack();
    if !view.error.is_empty() {
        return report(&ui, "the folder was refused");
    }
    if removing {
        if view.resuming {
            return report(&ui, "an interrupted pack was found, not a fresh folder");
        }
        click(&ui, "Remove files from the folder as they are packed");
        click(&ui, "Pack and remove files…");
        if !ui.get_pack_confirm_shown() {
            return report(&ui, "no confirmation was asked");
        }
        let name = folder.file_name().unwrap_or_default().to_string_lossy();
        type_text(&ui, &name);
        click(&ui, "Remove and pack");
    } else {
        if !view.resuming {
            return report(&ui, "no interrupted pack was found");
        }
        click(&ui, "Continue packing");
    }
    let w = ui.as_weak();
    wait_until(Duration::from_secs(300), move || {
        !matches!(
            w.unwrap().get_pack().phase,
            PackPhase::Working | PackPhase::Pausing | PackPhase::Idle
        )
    });
    report(&ui, "")
}

/// Prints the screen's state as one JSON line; a pack that finished is a
/// success.
fn report(ui: &MainWindow, problem: &str) -> ExitCode {
    let v = ui.get_pack();
    let phase = format!("{:?}", v.phase);
    let line = format!(
        "{{\"phase\":{},\"archive\":{},\"resuming\":{},\"files\":{},\"left\":{},\"error\":{},\"message\":{},\"problem\":{}}}",
        json(&phase),
        json(&v.archive),
        v.resuming,
        v.files,
        v.left,
        json(&v.error),
        json(&v.message),
        json(problem),
    );
    println!("{line}");
    if problem.is_empty() && v.phase == PackPhase::Done {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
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
            let _ = slint::quit_event_loop();
        } else if start.elapsed() > limit {
            let _ = slint::quit_event_loop();
        }
    });
    while !ok.get() && start.elapsed() <= limit {
        slint::run_event_loop().expect("running the event loop");
    }
    ok.get()
}

/// Clicks the middle of the control with this accessible label.
fn click(ui: &MainWindow, label: &str) {
    let _ = ui.window().take_snapshot();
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
    let _ = ui.window().take_snapshot();
}

/// Types into the focused field, which the prompt focuses when it opens.
fn type_text(ui: &MainWindow, text: &str) {
    let _ = ui.window().take_snapshot();
    for c in text.chars() {
        let text: slint::SharedString = c.to_string().into();
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    }
    let _ = ui.window().take_snapshot();
}
