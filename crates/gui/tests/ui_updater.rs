//! The app's side of update checks, with a stand-in for the update helper:
//! asked once, checked daily, the offer with plain-text notes and its three
//! buttons, no install while a job runs, install output read only up to
//! `ready`, and the 60-day reminder gone once checks are on.
use std::sync::{Arc, Mutex};

use hatchzip_gui::backend::Drops;
use hatchzip_gui::settings::Settings;
use hatchzip_gui::updater::Helper;
use hatchzip_gui::{MainWindow, main_window};
use i_slint_backend_testing::{ElementHandle, TestingBackend, TestingBackendOptions};
use slint::ComponentHandle;

const DAY: u64 = 24 * 60 * 60;
const NOW: u64 = 1_900_000_000;

const UPDATE: &str = r####"{"status":"update","version":"9.9.9","published":1899000000,"notes":"### Fixed\n\n- A fix ([#1](https://example.com/1)).","page":"https://github.com/xevrion/hatchzip/releases/tag/v9.9.9","asset":{"name":"HatchZip-x64-setup.exe","size":5}}"####;

/// A subcommand and the lines it prints.
type Answer = (&'static str, Vec<&'static str>);

/// Answers each subcommand with set lines, and keeps what it was asked.
#[derive(Clone, Default)]
struct Fake {
    asked: Arc<Mutex<Vec<Vec<String>>>>,
    answers: Arc<Mutex<Vec<Answer>>>,
    /// Starts a job, as a person could, while `install` downloads.
    job_during_install: Arc<std::sync::atomic::AtomicBool>,
}

impl Fake {
    fn answer(&self, command: &'static str, lines: &[&'static str]) {
        let mut answers = self.answers.lock().unwrap();
        answers.retain(|(c, _)| *c != command);
        answers.push((command, lines.to_vec()));
    }

    fn asked(&self, command: &str) -> Vec<Vec<String>> {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a[0] == command)
            .cloned()
            .collect()
    }
}

thread_local! {
    /// Run by the stand-in helper in the middle of a download, on the UI
    /// thread, as a person clicking around the app would.
    static DURING_DOWNLOAD: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

impl Helper for Fake {
    fn run(&self, args: &[String], line: &mut dyn FnMut(&str) -> bool) -> Result<(), String> {
        self.asked.lock().unwrap().push(args.to_vec());
        let answers = self.answers.lock().unwrap().clone();
        for (_, lines) in answers.iter().filter(|(c, _)| *c == args[0]) {
            for l in lines {
                if args[0] == "install" && l.contains("downloading") {
                    DURING_DOWNLOAD.with(|d| {
                        if let Some(f) = d.borrow().as_ref() {
                            f();
                        }
                    });
                }
                if args[0] == "install"
                    && l.contains("ready")
                    && self
                        .job_during_install
                        .load(std::sync::atomic::Ordering::Relaxed)
                {
                    main_window::pretend_job_running(true);
                }
                if !line(l) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

/// Saves a picture of the window when HATCHZIP_GUI_SHOTS names a folder.
fn shot(window: &slint::Window, name: &str) {
    let Some(dir) = std::env::var_os("HATCHZIP_GUI_SHOTS") else {
        return;
    };
    let start = std::time::Instant::now();
    while start.elapsed() < std::time::Duration::from_millis(400) {
        slint::platform::update_timers_and_animations();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let image = window.take_snapshot().expect("rendering a snapshot");
    let path = std::path::Path::new(&dir).join(format!("{name}.png"));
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
fn update_checks() {
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: false,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    drop(MainWindow::new().unwrap());
    slint::select_bundled_translation("en").unwrap();
    let fake = Fake::default();
    main_window::fake_updater(fake.clone());

    // Closing the question without an answer is no: not asked again.
    let closed = open(Settings::default());
    main_window::update_checks(NOW);
    let ask = main_window::update_ask_window().unwrap();
    ask.window()
        .dispatch_event(slint::platform::WindowEvent::CloseRequested);
    assert_eq!(
        main_window::current_settings().unwrap().check_updates,
        Some(false)
    );
    closed.hide().unwrap();

    // First start: asked once, nothing checked until the answer.
    let ui = open(Settings::default());
    main_window::update_checks(NOW);
    let ask = main_window::update_ask_window().expect("asked whether to check");
    assert!(ask.window().is_visible());
    shot(ask.window(), "update-ask");
    assert!(fake.asked("check").is_empty(), "checked before the answer");

    // Yes: checked at once, and the offer shows with the notes as text.
    fake.answer("check", &[UPDATE]);
    ask.invoke_answer(true);
    assert!(!ask.window().is_visible());
    let s = main_window::current_settings().unwrap();
    assert_eq!(s.check_updates, Some(true));
    assert_eq!(s.update_seen, Some(1_899_000_000));
    let offer = main_window::update_window().expect("the offer");
    assert!(offer.window().is_visible());
    assert_eq!(offer.get_version(), "9.9.9");
    assert_eq!(offer.get_notes(), "Fixed\n\n- A fix (#1).");
    assert!(offer.get_installs());
    assert_eq!(offer.get_installed_version(), env!("CARGO_PKG_VERSION"));
    shot(offer.window(), "update-offer");
    if std::env::var_os("HATCHZIP_GUI_SHOTS").is_some() {
        let palette = offer.global::<hatchzip_gui::Palette>();
        let original = palette.get_color_scheme();
        palette.set_color_scheme(slint::language::ColorScheme::Dark);
        shot(offer.window(), "update-offer-dark");
        palette.set_color_scheme(original);
    }
    let check = &fake.asked("check")[0];
    assert_eq!(&check[1..3], ["--current", hatchzip_gui::updates::VERSION]);
    assert!(!check.iter().any(|a| a.contains('?')));

    // Update now while a job runs: refused, and the helper isn't asked.
    main_window::pretend_job_running(true);
    offer.invoke_update_now();
    assert_eq!(
        offer.get_status(),
        "An extraction or a pack is running. Update once it is done."
    );
    assert!(fake.asked("install").is_empty());
    main_window::pretend_job_running(false);

    // Other HatchZip programs running: the helper says so, nothing quits.
    fake.answer(
        "install",
        &[
            r#"{"status":"downloading","done":1,"total":2}"#,
            r#"{"status":"busy","programs":["hatchzip.exe"]}"#,
        ],
    );
    offer.invoke_update_now();
    assert_eq!(
        offer.get_status(),
        "Close the other HatchZip windows and programs first, then try again: hatchzip.exe"
    );
    assert!(!offer.get_working());
    shot(offer.window(), "update-busy");
    offer.window().take_snapshot().unwrap();
    let size = offer
        .window()
        .size()
        .to_logical(offer.window().scale_factor());
    let later = ElementHandle::find_by_accessible_label(&offer, "Later")
        .next()
        .unwrap();
    assert!(later.absolute_position().y + later.size().height <= size.height);
    let install = &fake.asked("install")[0];
    for flag in ["--version", "--asset", "--app-pid", "--relaunch", "--seen"] {
        assert!(install.iter().any(|a| a == flag), "{flag} in {install:?}");
    }
    assert!(install.iter().any(|a| a == "9.9.9"));

    // During the download, the buttons that start work, Resume and Skip
    // damaged included, start nothing: each brings the download back.
    let weak_ui = ui.as_weak();
    let weak_offer = offer.as_weak();
    let blocked = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = blocked.clone();
    DURING_DOWNLOAD.with(|d| {
        *d.borrow_mut() = Some(Box::new(move || {
            let (ui, offer) = (weak_ui.upgrade().unwrap(), weak_offer.upgrade().unwrap());
            let starts: [&dyn Fn(); 4] = [
                &|| ui.invoke_resume(),
                &|| ui.invoke_skip_damaged(),
                &|| ui.invoke_test(),
                &|| ui.invoke_extract_inside(),
            ];
            for start in starts {
                offer.hide().unwrap();
                start();
                if offer.window().is_visible() {
                    count.set(count.get() + 1);
                }
            }
        }));
    });
    fake.answer(
        "install",
        &[
            r#"{"status":"downloading","done":1,"total":2}"#,
            r#"{"status":"error","message":"stopped by the test"}"#,
        ],
    );
    offer.invoke_update_now();
    assert_eq!(
        blocked.get(),
        4,
        "a start that wasn't held during the download"
    );
    DURING_DOWNLOAD.with(|d| *d.borrow_mut() = None);
    assert!(offer.window().is_visible(), "shown again with how it ended");
    assert!(!main_window::update_downloading());
    offer.set_installs(true);

    // A job started while the update downloaded: at ready the app does not
    // quit, so the job goes on; the helper gives up when the app stays.
    fake.answer(
        "install",
        &[r#"{"status":"ready","version":"9.9.9","signature":"valid"}"#],
    );
    fake.job_during_install
        .store(true, std::sync::atomic::Ordering::Relaxed);
    offer.invoke_update_now();
    assert!(offer.window().is_visible(), "quit with a job running");
    assert_eq!(
        offer.get_status(),
        "An extraction or a pack is running. Update once it is done."
    );
    fake.job_during_install
        .store(false, std::sync::atomic::Ordering::Relaxed);
    main_window::pretend_job_running(false);

    // Ready: the app hides the offer to quit, and nothing after ready is read.
    fake.answer(
        "install",
        &[
            r#"{"status":"ready","version":"9.9.9","signature":"valid"}"#,
            r#"{"status":"error","message":"never read"}"#,
        ],
    );
    offer.invoke_update_now();
    assert!(!offer.window().is_visible());

    // Skip this version: not offered again by the next day's check.
    let ui2 = open(Settings {
        check_updates: Some(true),
        update_checked: Some(NOW - 2 * DAY),
        ..Settings::default()
    });
    main_window::update_checks(NOW);
    let offer = main_window::update_window().unwrap();
    assert!(offer.window().is_visible());
    offer.invoke_skip();
    assert_eq!(
        main_window::current_settings()
            .unwrap()
            .skipped_version
            .as_deref(),
        Some("9.9.9")
    );
    let checks = fake.asked("check").len();
    main_window::update_checks(NOW + 2 * DAY);
    assert_eq!(
        fake.asked("check").len(),
        checks + 1,
        "checked the next day"
    );
    assert!(!offer.window().is_visible(), "a skipped version came back");
    // Not again the same day.
    main_window::update_checks(NOW + 2 * DAY + 60);
    assert_eq!(fake.asked("check").len(), checks + 1);
    ui2.hide().unwrap();

    // An offer found while a job runs waits until the job is done.
    fake.answer("check", &[UPDATE]);
    let ui6 = open(Settings {
        check_updates: Some(true),
        ..Settings::default()
    });
    main_window::pretend_job_running(true);
    main_window::check_for_updates();
    assert!(
        main_window::update_window().is_none_or(|w| !w.window().is_visible()),
        "an offer in the middle of a job"
    );
    main_window::pretend_job_running(false);
    main_window::update_idle();
    let offer = main_window::update_window().unwrap();
    assert!(offer.window().is_visible());
    // Something else for the window while it shows the offer waits its turn.
    fake.answer("check", &[r#"{"status":"current","published":1899000000}"#]);
    main_window::check_for_updates();
    assert_eq!(offer.get_version(), "9.9.9");
    assert!(!offer.get_message_only());
    // The same window keeps its height when the release notes disappear.
    // Render each state so the button's size reflects the new layout.
    let button_height = |label: &str| {
        offer.window().take_snapshot().unwrap();
        ElementHandle::find_by_accessible_label(&offer, label)
            .next()
            .expect(label)
            .size()
            .height
    };
    let later_height = button_height("Later");
    offer.invoke_later();
    assert!(offer.get_message_only(), "the queued message after Later");
    assert_eq!(button_height("Close"), later_height);
    offer.invoke_later();
    ui6.hide().unwrap();

    // Help > Check for updates asks now, and says when there is nothing new.
    fake.answer("check", &[r#"{"status":"current","published":1899000000}"#]);
    main_window::check_for_updates();
    let message = main_window::update_window().unwrap();
    assert!(message.get_message_only());
    assert_eq!(message.get_message_title(), "HatchZip is up to date");

    // Checks off: never asked again, never checked.
    let ui3 = open(Settings {
        check_updates: Some(false),
        ..Settings::default()
    });
    let checks = fake.asked("check").len();
    main_window::update_checks(NOW + 10 * DAY);
    assert_eq!(fake.asked("check").len(), checks);
    ui3.hide().unwrap();

    // A failed install is reported on the next start.
    fake.answer(
        "result",
        &[r#"{"status":"failed","version":"9.9.9","message":"the setup installer stopped with exit code: 2"}"#],
    );
    let ui4 = open(Settings {
        check_updates: Some(false),
        ..Settings::default()
    });
    main_window::update_checks(NOW);
    let message = main_window::update_window().unwrap();
    assert!(message.window().is_visible());
    assert_eq!(
        message.get_message_title(),
        "The update to HatchZip 9.9.9 did not finish"
    );
    assert_eq!(
        message.get_status(),
        "The update could not be installed: the setup installer stopped with exit code: 2"
    );
    ui4.hide().unwrap();

    // With checks on, the 60-day reminder stays away.
    let ui5 = open(Settings {
        check_updates: Some(true),
        last_version: Some(hatchzip_gui::updates::VERSION.into()),
        ..Settings::default()
    });
    main_window::startup_notices(true, Some(NOW - 400 * DAY), NOW);
    assert_eq!(ui5.get_old_version_text(), "");
    ui5.hide().unwrap();
    ui.hide().unwrap();
}
