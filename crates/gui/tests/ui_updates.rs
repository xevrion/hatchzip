//! The notices about the app's own version, driven with a set clock: What's
//! new after an update and never on a first install, the reminder once the
//! build is 60 days old and not again within 14 days, and the switches that
//! turn both off. Set HATCHZIP_GUI_SHOTS to a folder to save screenshots.
use std::path::Path;
use std::time::{Duration, Instant};

use hatchzip_gui::backend::Drops;
use hatchzip_gui::settings::Settings;
use hatchzip_gui::{MainWindow, Palette, UpdateCommandWindow, main_window, updates};
use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
use slint::language::ColorScheme;
use slint::platform::WindowEvent;
use slint::{ComponentHandle, Model};

const DAY: u64 = 24 * 60 * 60;
const BUILT: u64 = 1_800_000_000;

fn press_escape(w: &slint::Window) {
    let text: slint::SharedString = slint::platform::Key::Escape.into();
    w.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    w.dispatch_event(WindowEvent::KeyReleased { text });
}

fn shot(window: &slint::Window, name: &str) {
    let Some(dir) = std::env::var_os("HATCHZIP_GUI_SHOTS") else {
        return;
    };
    // Let the window lay out and fade in, as a person would see it.
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(400) {
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(10));
    }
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

fn open(settings: Settings) -> MainWindow {
    let drops = Drops::default();
    main_window::build(None, &drops, settings, None).unwrap()
}

#[test]
fn version_notices() {
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: false,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    drop(MainWindow::new().unwrap());
    slint::select_bundled_translation("en").unwrap();

    // A first install: no notes, and a fresh build has no reminder.
    let ui = open(Settings::default());
    main_window::startup_notices(false, Some(BUILT), BUILT + 10 * DAY);
    assert!(main_window::whats_new_window().is_none());
    assert_eq!(ui.get_old_version_text(), "");
    ui.hide().unwrap();

    // The same version again shows nothing either.
    let ui = open(Settings {
        last_version: Some(updates::VERSION.into()),
        ..Settings::default()
    });
    main_window::startup_notices(true, Some(BUILT), BUILT + 10 * DAY);
    assert!(main_window::whats_new_window().is_none());
    ui.hide().unwrap();

    // Updated from an older version, and the build is 61 days old.
    for scheme in [ColorScheme::Light, ColorScheme::Dark] {
        let ui = open(Settings {
            last_version: Some("0.0.1".into()),
            ..Settings::default()
        });
        ui.global::<Palette>().set_color_scheme(scheme);
        let now = BUILT + 61 * DAY;
        main_window::startup_notices(true, Some(BUILT), now);
        // A version bumped before its CHANGELOG section has no notes, and
        // then no window.
        let notes = main_window::whats_new_window();
        assert_eq!(notes.is_some(), !updates::highlights().is_empty());
        if let Some(notes) = &notes {
            notes.global::<Palette>().set_color_scheme(scheme);
            assert!(notes.window().is_visible());
            assert_eq!(notes.get_version(), updates::VERSION);
            assert_eq!(
                notes.get_highlights().row_count(),
                updates::highlights().len()
            );
        }
        assert_eq!(
            ui.get_old_version_text(),
            "This version is 2 months old. Newer versions may have fixes."
        );
        shot(ui.window(), &format!("old-version-{scheme:?}"));
        if let Some(notes) = &notes {
            shot(notes.window(), &format!("whats-new-{scheme:?}"));
            press_escape(notes.window());
            assert!(!notes.window().is_visible(), "Escape closes What's new");
        }
        ui.invoke_hide_old_version();
        assert_eq!(ui.get_old_version_text(), "");

        // Started again 13 days later: the version was saved and the
        // reminder was shown, so neither comes back yet.
        main_window::startup_notices(true, Some(BUILT), now + 13 * DAY);
        assert!(notes.as_ref().is_none_or(|n| !n.window().is_visible()));
        assert_eq!(ui.get_old_version_text(), "");
        // After 14 days the reminder is due again; the notes are not.
        main_window::startup_notices(true, Some(BUILT), now + 14 * DAY);
        assert!(notes.as_ref().is_none_or(|n| !n.window().is_visible()));
        assert_ne!(ui.get_old_version_text(), "");
        ui.hide().unwrap();
    }

    // Both turned off in Settings.
    let ui = open(Settings {
        last_version: Some("0.0.1".into()),
        whats_new: false,
        old_version_reminder: false,
        ..Settings::default()
    });
    main_window::startup_notices(true, Some(BUILT), BUILT + 400 * DAY);
    assert!(main_window::whats_new_window().is_none());
    assert_eq!(ui.get_old_version_text(), "");
    ui.hide().unwrap();

    // The window Check for updates opens for a package manager's install,
    // which this test can't pretend to be; drawn on its own.
    let command = UpdateCommandWindow::new().unwrap();
    command.set_manager("Homebrew".into());
    command.set_command("brew upgrade --cask xevrion/tap/hatchzip".into());
    command.show().unwrap();
    shot(command.window(), "update-command");
    press_escape(command.window());
    // Escape only asks; the app's handler hides it.
    command.hide().unwrap();

    // Started with an archive, the start screen never shows, so the reminder
    // is neither shown nor counted: it comes on the next plain start.
    let ui = open(Settings::default());
    ui.set_screen(hatchzip_gui::Screen::Loading);
    main_window::startup_notices(true, Some(BUILT), BUILT + 61 * DAY);
    assert_eq!(ui.get_old_version_text(), "");
    ui.set_screen(hatchzip_gui::Screen::Empty);
    main_window::startup_notices(true, Some(BUILT), BUILT + 62 * DAY);
    assert_ne!(ui.get_old_version_text(), "");
    ui.hide().unwrap();

    // A build that could not tell its date never reminds.
    let ui = open(Settings::default());
    main_window::startup_notices(true, None, BUILT + 400 * DAY);
    assert_eq!(ui.get_old_version_text(), "");
    ui.hide().unwrap();
}
