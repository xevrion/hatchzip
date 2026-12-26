//! Packing a folder from the main window with the keyboard alone: Tab and
//! Shift+Tab through every control, Return on the start button only when
//! the plan allows it, and the prompt before a pack that removes files,
//! which Escape cancels and Return can't get past without the folder's
//! name.
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use hatchzip_gui::backend::Drops;
use hatchzip_gui::settings::Settings;
use hatchzip_gui::{MainWindow, PackPhase, Screen, main_window};
use i_slint_backend_testing::{ElementHandle, TestingBackend, TestingBackendOptions};
use i_slint_core::accessibility::AccessibleStringProperty;
use i_slint_core::item_tree::ParentItemTraversalMode;
use i_slint_core::window::WindowInner;
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalSize, SharedString, Timer, TimerMode};

fn press(w: &MainWindow, key: impl Into<SharedString>) {
    let text = key.into();
    w.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    w.window().dispatch_event(WindowEvent::KeyReleased { text });
}

fn shift_tab(w: &MainWindow) {
    let shift: SharedString = Key::Shift.into();
    w.window().dispatch_event(WindowEvent::KeyPressed {
        text: shift.clone(),
    });
    press(w, Key::Backtab);
    w.window()
        .dispatch_event(WindowEvent::KeyReleased { text: shift });
}

/// Empties the focused field and types `text` into it.
fn type_text(w: &MainWindow, text: &str) {
    for _ in 0..20 {
        press(w, Key::Backspace);
    }
    for c in text.chars() {
        press(w, c);
    }
}

/// The accessible name of the control the focused item belongs to,
/// "screen" for the Pack screen's own scope, or "nothing".
fn focused(w: &MainWindow) -> String {
    let inner = WindowInner::from_pub(w.window());
    let mut item = inner.focus_item.borrow().upgrade();
    if item.is_none() {
        return "nothing".into();
    }
    while let Some(i) = item {
        if i.is_accessible()
            && let Some(label) = i.accessible_string_property(AccessibleStringProperty::Label)
            && !label.is_empty()
        {
            return label.into();
        }
        item = i.parent_item(ParentItemTraversalMode::StopAtPopups);
    }
    "screen".into()
}

/// Every stop Tab (or Shift+Tab) makes, from the first until it comes
/// round to it again.
fn tab_cycle(w: &MainWindow, back: bool) -> Vec<String> {
    let step = |w: &MainWindow| {
        if back {
            shift_tab(w);
        } else {
            press(w, Key::Tab);
        }
        focused(w)
    };
    let first = step(w);
    let mut stops = vec![first.clone()];
    for _ in 0..20 {
        let now = step(w);
        if now == first {
            return stops;
        }
        stops.push(now);
    }
    panic!("Tab never came back to {first}: {stops:?}");
}

/// Tabs forward to the control named `label`.
fn tab_to(w: &MainWindow, label: &str) {
    for _ in 0..20 {
        if focused(w) == label {
            return;
        }
        press(w, Key::Tab);
    }
    panic!("Tab never reached {label}");
}

fn wait_until(what: &str, done: impl Fn() -> bool + 'static) {
    let ok = Rc::new(Cell::new(false));
    let start = Instant::now();
    let timer = Timer::default();
    let o = ok.clone();
    timer.start(TimerMode::Repeated, Duration::from_millis(5), move || {
        if done() || start.elapsed() > Duration::from_secs(30) {
            o.set(done());
            let _ = slint::quit_event_loop();
        }
    });
    while !ok.get() && start.elapsed() <= Duration::from_secs(30) {
        slint::run_event_loop().unwrap();
    }
    assert!(ok.get(), "timed out waiting for {what}");
}

fn make_folder(dir: &Path) -> PathBuf {
    let folder = dir.join("Photos");
    std::fs::create_dir_all(folder.join("2024")).unwrap();
    std::fs::write(folder.join("notes.txt"), b"Trip notes.\n").unwrap();
    for i in 0..4u8 {
        std::fs::write(
            folder.join("2024").join(format!("img{i}.jpg")),
            vec![i; 5_000],
        )
        .unwrap();
    }
    folder
}

/// Files under `folder`; none once a pack that removes them took the
/// folder too.
fn files_in(folder: &Path) -> usize {
    if !folder.exists() {
        return 0;
    }
    let mut n = 0;
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else {
                n += 1;
            }
        }
    }
    n
}

fn assert_zip_only(ui: &MainWindow) {
    drawn(ui);
    let seven = ElementHandle::find_by_accessible_label(ui, "7z")
        .next()
        .unwrap();
    assert_eq!(seven.accessible_enabled(), Some(false));
    assert_eq!(
        seven.accessible_description().unwrap(),
        "7z keeps the source files. Removing files from the folder requires ZIP."
    );
    // Exercise the Rust guard even though the button cannot be clicked.
    ui.invoke_pack_format(true);
    assert_eq!(ui.get_pack().phase, PackPhase::Idle);
    assert!(!ui.get_pack().seven);
}

fn open_plan(ui: &MainWindow, drops: &Drops, folder: &Path) {
    (drops.on_drop.borrow().as_ref().unwrap())(folder.to_path_buf());
    let w = ui.as_weak();
    wait_until("the pack plan", move || {
        w.unwrap().get_pack().phase == PackPhase::Idle
    });
    assert_eq!(ui.get_screen(), Screen::Pack);
    assert_eq!(ui.get_pack().error, "");
    drawn(ui);
}

/// Draws the window once, as the event loop would: the screen's controls
/// are made, and their `init` run, when they are first drawn.
fn drawn(ui: &MainWindow) {
    let _ = ui.window().take_snapshot().unwrap();
}

#[test]
fn the_keyboard_packs_a_folder() {
    let data = tempfile::tempdir().unwrap();
    // SAFETY: no other thread exists yet in this one-test binary.
    unsafe { std::env::set_var("HATCHZIP_STATE_DIR", data.path().join("state")) };
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: true,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    // Translations are registered with the first window made.
    drop(MainWindow::new().unwrap());
    slint::select_bundled_translation("en").unwrap();

    let folder = make_folder(data.path());
    let archive = std::fs::canonicalize(data.path())
        .unwrap()
        .join("Photos.zip");
    let drops = Drops::default();
    let settings = Settings {
        keep_free: 0,
        ..Settings::default()
    };
    let ui = main_window::build(None, &drops, settings, None).unwrap();
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    ui.show().unwrap();
    open_plan(&ui, &drops, &folder);

    let sheet = ElementHandle::find_by_element_id(&ui, "PackScreen::pack-sheet")
        .next()
        .expect("Pack opens as a sheet");
    let plan_height = sheet.size().height;
    assert!(sheet.size().width < 640. && plan_height < 660.);

    let plan_stops = [
        "ZIP",
        "7z",
        "Choose…",
        "Remove files from the folder as they are packed",
        "Protect with a password",
        "Cancel",
        "Pack",
    ];
    assert_eq!(
        focused(&ui),
        "screen",
        "the screen has the keyboard on open"
    );

    // Tab and Shift+Tab reach every control in order and wrap around.
    assert_eq!(tab_cycle(&ui, false), plan_stops);
    let mut back = plan_stops.to_vec();
    back.reverse();
    assert_eq!(tab_cycle(&ui, true), back);

    // Escape goes back from the screen and from every control on it.
    for stop in 0..=plan_stops.len() {
        if stop > 0 {
            tab_to(&ui, plan_stops[stop - 1]);
        }
        let at = focused(&ui);
        press(&ui, Key::Escape);
        assert_eq!(ui.get_screen(), Screen::Empty, "Escape on {at}");
        open_plan(&ui, &drops, &folder);
    }

    // Space on the password box shows the two fields and Show password.
    // Pack is not a stop until both hold the same password, and is again
    // once the box is cleared.
    tab_to(&ui, "Protect with a password");
    press(&ui, Key::Space);
    assert!(ui.get_pack_protect());
    // Protecting the ZIP does not lock out 7z, which encrypts too.
    drawn(&ui);
    // The password fields grow the sheet. At minimum window size they
    // scroll, with the action row still in view.
    let expanded = ElementHandle::find_by_element_id(&ui, "PackScreen::pack-sheet")
        .next()
        .unwrap();
    assert!(expanded.size().height > plan_height);
    ui.window().set_size(LogicalSize::new(640., 440.));
    drawn(&ui);
    let action = ElementHandle::find_by_accessible_label(&ui, "Pack")
        .next()
        .unwrap();
    let bottom = action.absolute_position().y + action.size().height;
    assert!(bottom <= expanded.absolute_position().y + expanded.size().height);
    assert!(bottom <= 440.);
    ui.window().set_size(LogicalSize::new(980., 660.));
    drawn(&ui);
    let seven = ElementHandle::find_by_accessible_label(&ui, "7z")
        .next()
        .unwrap();
    assert_eq!(seven.accessible_enabled(), Some(true));
    assert_eq!(seven.accessible_description().unwrap(), "");
    let protected = [
        "ZIP",
        "7z",
        "Choose…",
        "Remove files from the folder as they are packed",
        "Protect with a password",
        "Password",
        "Confirm password",
        "Show password",
        "Cancel",
    ];
    // Each cycle starts after the focused stop, so from the last one.
    tab_to(&ui, "Cancel");
    assert_eq!(tab_cycle(&ui, false), protected, "no password yet");
    tab_to(&ui, "Password");
    type_text(&ui, "secret");
    tab_to(&ui, "Confirm password");
    type_text(&ui, "secreT");
    tab_to(&ui, "Cancel");
    assert_eq!(tab_cycle(&ui, false), protected, "the two differ");
    tab_to(&ui, "Confirm password");
    type_text(&ui, "secret");
    assert_eq!(ui.get_pack_password(), ui.get_pack_password_again());
    let mut ready = protected.to_vec();
    ready.push("Pack");
    tab_to(&ui, "Pack");
    assert_eq!(tab_cycle(&ui, false), ready, "the two match");
    tab_to(&ui, "Protect with a password");
    press(&ui, Key::Space);
    assert!(!ui.get_pack_protect());
    drawn(&ui);
    tab_to(&ui, "Pack");
    assert_eq!(tab_cycle(&ui, false), plan_stops);
    press(&ui, Key::Escape);
    open_plan(&ui, &drops, &folder);
    assert!(
        !ui.get_pack_protect(),
        "a new plan starts without a password"
    );
    assert_eq!(ui.get_pack_password(), "");

    // With a reserve no disk has, the plan doesn't fit: Pack is not a stop,
    // and Return anywhere it can't go back starts nothing.
    press(&ui, Key::Escape);
    ui.invoke_keep_free_edited("999999".into());
    open_plan(&ui, &drops, &folder);
    assert!(!ui.get_pack().keep_plan.fits);
    assert_eq!(
        tab_cycle(&ui, false),
        &plan_stops[..plan_stops.len() - 1],
        "a pack that can't start is not a stop"
    );
    tab_to(&ui, "Choose…");
    press(&ui, Key::Tab);
    press(&ui, Key::Return);
    assert_eq!(ui.get_pack().phase, PackPhase::Idle);
    assert!(!ui.get_pack_confirm_shown());
    assert!(!archive.exists(), "a pack that doesn't fit started");
    press(&ui, Key::Escape);
    ui.invoke_keep_free_edited("0".into());
    open_plan(&ui, &drops, &folder);
    assert!(ui.get_pack().keep_plan.fits);

    // Changing the format replans the destination. The 7z path cannot
    // enter the ZIP-only removal flow, but takes a password like ZIP.
    tab_to(&ui, "7z");
    press(&ui, Key::Return);
    drawn(&ui);
    assert_eq!(focused(&ui), "7z", "while replanning");
    let w = ui.as_weak();
    wait_until("7z plan", move || {
        w.unwrap().get_pack().phase == PackPhase::Idle
    });
    drawn(&ui);
    assert_eq!(focused(&ui), "7z", "after replanning");
    assert!(ui.get_pack().seven);
    assert!(ui.get_pack().archive.ends_with("Photos.7z"));
    ui.invoke_pack_put_back();
    assert_eq!(ui.get_pack().phase, PackPhase::Idle);
    assert_eq!(
        tab_cycle(&ui, false),
        [
            "Choose…",
            "Protect with a password",
            "Cancel",
            "Pack",
            "ZIP",
            "7z"
        ]
    );
    tab_to(&ui, "Pack");
    press(&ui, Key::Return);
    let w = ui.as_weak();
    wait_until("7z pack", move || {
        matches!(
            w.unwrap().get_pack().phase,
            PackPhase::Done | PackPhase::Failed
        )
    });
    assert_eq!(
        ui.get_pack().phase,
        PackPhase::Done,
        "{}",
        ui.get_pack().message
    );
    let seven = archive.with_extension("7z");
    let mut index =
        sevenz_rust2::ArchiveReader::new(std::fs::File::open(&seven).unwrap(), Default::default())
            .unwrap();
    let mut read = 0;
    index
        .for_each_entries(|entry, data| {
            if !entry.is_directory() {
                let mut bytes = Vec::new();
                data.read_to_end(&mut bytes)?;
                assert_eq!(bytes, std::fs::read(folder.join(entry.name())).unwrap());
                read += 1;
            }
            Ok(true)
        })
        .unwrap();
    assert_eq!(read, 5);
    assert_eq!(files_in(&folder), 5);
    assert!(!archive.exists());
    drop(index);
    std::fs::remove_file(seven).unwrap();
    press(&ui, Key::Escape);
    open_plan(&ui, &drops, &folder);
    assert!(!ui.get_pack().seven);

    // 7z with a password from the screen encrypts the data and the index
    // and leaves the folder in place.
    tab_to(&ui, "7z");
    press(&ui, Key::Return);
    let w = ui.as_weak();
    wait_until("7z plan for password", move || {
        w.unwrap().get_pack().phase == PackPhase::Idle
    });
    drawn(&ui);
    tab_to(&ui, "Protect with a password");
    press(&ui, Key::Space);
    assert!(ui.get_pack_protect());
    tab_to(&ui, "Password");
    type_text(&ui, "secret");
    tab_to(&ui, "Confirm password");
    type_text(&ui, "secret");
    tab_to(&ui, "Pack");
    press(&ui, Key::Return);
    let w = ui.as_weak();
    wait_until("encrypted 7z pack", move || {
        matches!(
            w.unwrap().get_pack().phase,
            PackPhase::Done | PackPhase::Failed
        )
    });
    assert_eq!(
        ui.get_pack().phase,
        PackPhase::Done,
        "{}",
        ui.get_pack().message
    );
    let seven = archive.with_extension("7z");
    assert!(seven.exists());
    assert!(
        sevenz_rust2::ArchiveReader::new(
            std::fs::File::open(&seven).unwrap(),
            sevenz_rust2::Password::empty()
        )
        .is_err(),
        "the 7z archive opened without its password"
    );
    let mut reader = sevenz_rust2::ArchiveReader::new(
        std::fs::File::open(&seven).unwrap(),
        sevenz_rust2::Password::new("secret"),
    )
    .unwrap();
    assert_eq!(reader.read_file("notes.txt").unwrap(), b"Trip notes.\n");
    assert_eq!(files_in(&folder), 5);
    drop(reader);
    std::fs::remove_file(seven).unwrap();
    press(&ui, Key::Escape);
    open_plan(&ui, &drops, &folder);
    assert!(!ui.get_pack().seven);

    // Return on Pack with a plan that fits packs, and keeps the folder.
    tab_to(&ui, "Pack");
    press(&ui, Key::Return);
    let w = ui.as_weak();
    wait_until("the pack that keeps the folder", move || {
        matches!(
            w.unwrap().get_pack().phase,
            PackPhase::Done | PackPhase::Failed
        )
    });
    assert_eq!(
        ui.get_pack().phase,
        PackPhase::Done,
        "{}",
        ui.get_pack().message
    );
    assert!(archive.exists());
    assert_eq!(files_in(&folder), 5, "keeping the folder changed it");
    std::fs::remove_file(&archive).unwrap();
    press(&ui, Key::Escape);
    assert_eq!(ui.get_screen(), Screen::Empty);

    // Space on the check box chooses removing files; the start button then
    // only asks.
    open_plan(&ui, &drops, &folder);
    let ask = |ui: &MainWindow| {
        tab_to(ui, "Remove files from the folder as they are packed");
        if !ui.get_pack_remove() {
            press(ui, Key::Space);
        }
        assert!(ui.get_pack_remove());
        assert_zip_only(ui);
        tab_to(ui, "Pack and remove files…");
        press(ui, Key::Return);
        assert!(ui.get_pack_confirm_shown(), "removing files asks first");
        assert_eq!(
            focused(ui),
            "Folder name",
            "the name field has the keyboard"
        );
    };
    // Nothing was packed or removed, and nothing is running.
    let untouched = |ui: &MainWindow, what: &str| {
        assert_eq!(
            ui.get_pack().phase,
            PackPhase::Idle,
            "{what} started a pack"
        );
        assert_eq!(files_in(&folder), 5, "{what} removed files");
        assert!(!archive.exists(), "{what} wrote the archive");
    };
    ask(&ui);
    untouched(&ui, "the start button");

    // Tab stays in the prompt: the field and Cancel, since Remove and pack
    // is enabled only once the name is typed.
    assert_eq!(tab_cycle(&ui, false), ["Cancel", "Folder name"]);
    assert_eq!(tab_cycle(&ui, true), ["Folder name", "Cancel"]);

    // Return does not start the pack until the folder's name is typed:
    // not with the field empty, nor a wrong name, nor part of the name,
    // nor on Cancel.
    for typed in ["", "photos", "Photo", "Photos ", " Photos", "Photos/"] {
        assert_eq!(focused(&ui), "Folder name");
        type_text(&ui, typed);
        press(&ui, Key::Return);
        assert!(ui.get_pack_confirm_shown(), "Return with {typed:?}");
        untouched(&ui, &format!("Return with {typed:?}"));
        press(&ui, Key::Tab);
        assert_eq!(focused(&ui), "Cancel", "with {typed:?}");
        press(&ui, Key::Tab);
    }
    type_text(&ui, "Photos");
    tab_to(&ui, "Cancel");
    press(&ui, Key::Return);
    assert!(!ui.get_pack_confirm_shown(), "Return on Cancel cancels");
    untouched(&ui, "Return on Cancel");
    assert_eq!(
        focused(&ui),
        "screen",
        "the keyboard comes back to the screen"
    );

    // Escape cancels the prompt from the field and from Cancel, and then,
    // with the prompt gone, goes back.
    for stop in ["Folder name", "Cancel"] {
        ask(&ui);
        tab_to(&ui, stop);
        press(&ui, Key::Escape);
        assert!(!ui.get_pack_confirm_shown(), "Escape on {stop}");
        assert_eq!(ui.get_screen(), Screen::Pack, "Escape on {stop}");
        untouched(&ui, &format!("Escape on {stop}"));
        assert_eq!(focused(&ui), "screen");
    }
    press(&ui, Key::Escape);
    assert_eq!(ui.get_screen(), Screen::Empty);

    // With the name typed, Remove and pack is a stop, and Return on it
    // packs and removes the files.
    open_plan(&ui, &drops, &folder);
    ask(&ui);
    type_text(&ui, "Photos");
    untouched(&ui, "typing the name");
    assert_eq!(
        tab_cycle(&ui, false),
        ["Cancel", "Remove and pack", "Folder name"]
    );
    assert_eq!(
        tab_cycle(&ui, true),
        ["Folder name", "Remove and pack", "Cancel"]
    );
    tab_to(&ui, "Remove and pack");
    press(&ui, Key::Return);
    assert!(!ui.get_pack_confirm_shown());
    let w = ui.as_weak();
    wait_until("the pack that removes files", move || {
        matches!(
            w.unwrap().get_pack().phase,
            PackPhase::Done | PackPhase::Failed
        )
    });
    assert_eq!(
        ui.get_pack().phase,
        PackPhase::Done,
        "{}",
        ui.get_pack().message
    );
    assert!(archive.exists());
    assert_eq!(files_in(&folder), 0, "the packed files were removed");

    // So does Return in the field once the name matches.
    press(&ui, Key::Escape);
    std::fs::remove_file(&archive).unwrap();
    let folder = make_folder(data.path());
    open_plan(&ui, &drops, &folder);
    ask(&ui);
    type_text(&ui, "Photos");
    press(&ui, Key::Return);
    assert!(!ui.get_pack_confirm_shown());
    let w = ui.as_weak();
    wait_until("the pack that removes files", move || {
        matches!(
            w.unwrap().get_pack().phase,
            PackPhase::Done | PackPhase::Failed
        )
    });
    assert_eq!(ui.get_pack().phase, PackPhase::Done);
    assert!(archive.exists());
    assert_eq!(files_in(&folder), 0);
}
