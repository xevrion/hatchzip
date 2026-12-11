//! Drives archive entry opening and the edit-confirmation flow headlessly.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use hatchzip_gui::backend::Drops;
use hatchzip_gui::settings::Settings;
use hatchzip_gui::{MainWindow, Screen, main_window};
use i_slint_backend_testing::{ElementHandle, TestingBackend, TestingBackendOptions};
use slint::{ComponentHandle, Model, Timer, TimerMode};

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

#[test]
fn opening_editing_and_saving_only_changes_the_selected_zip_entry() {
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: true,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    drop(MainWindow::new().unwrap());
    slint::select_bundled_translation("en").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("example.zip");
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    for name in ["manual.pdf", "program.exe", "setup.msi", "shortcut.lnk"] {
        zip.start_file(name, options).unwrap();
        std::io::Write::write_all(&mut zip, b"test bytes, never executed").unwrap();
    }
    zip.finish().unwrap();
    let original = std::fs::read(&path).unwrap();

    let ui = main_window::build(
        Some(path.clone()),
        &Drops::default(),
        Settings {
            keep_free: 0,
            ..Settings::default()
        },
        None,
    )
    .unwrap();
    let w = ui.as_weak();
    wait_until("the archive to open", move || {
        w.unwrap().get_screen() == Screen::Opened
    });
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Open from archive…")
            .next()
            .is_some()
    );

    let windows = std::env::consts::OS == "windows";
    assert!(ui.get_entries().row_data(0).unwrap().can_open);
    assert_eq!(ui.get_entries().row_data(1).unwrap().can_open, windows);
    assert_eq!(ui.get_entries().row_data(2).unwrap().can_open, windows);
    ui.invoke_open_entry(3);
    assert!(!ui.get_open_entry_asked());
    assert!(!ui.get_open_entry_preparing());
    if windows {
        for (row, name) in [(1, "program.exe"), (2, "setup.msi")] {
            ui.invoke_open_entry(row);
            assert!(ui.get_open_entry_asked());
            assert_eq!(ui.get_open_entry_name().as_str(), name);
            assert!(!ui.get_open_entry_preparing());
            ui.invoke_open_entry_cancel();
            assert!(!ui.get_open_entry_asked());
            assert!(!ui.get_open_entry_preparing());
        }
    }

    main_window::edit_opened_document(|file| {
        assert_eq!(std::fs::read(file).unwrap(), b"test bytes, never executed");
        std::fs::write(file, b"new notes").unwrap();
    });
    ui.invoke_open_entry(0);
    let w = ui.as_weak();
    wait_until(
        "the change confirmation after the editor closes",
        move || w.unwrap().get_edit_save_asked(),
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    ui.invoke_cancel_edit();
    assert!(!ui.get_edit_save_asked());
    assert!(ui.get_editing_entry());
    ui.invoke_finish_editing();
    let w = ui.as_weak();
    wait_until("the change confirmation after Finish editing", move || {
        w.unwrap().get_edit_save_asked()
    });
    ui.invoke_save_edit();
    let w = ui.as_weak();
    wait_until("the ZIP to reopen after the change was saved", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && !ui.get_open_entry_preparing()
    });
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
    assert_eq!(zip.len(), 4);
    let mut content = Vec::new();
    std::io::Read::read_to_end(&mut zip.by_name("manual.pdf").unwrap(), &mut content).unwrap();
    assert_eq!(content, b"new notes");
    content.clear();
    std::io::Read::read_to_end(&mut zip.by_name("program.exe").unwrap(), &mut content).unwrap();
    assert_eq!(content, b"test bytes, never executed");
    drop(zip);

    let after_save = std::fs::read(&path).unwrap();
    let temporary = Rc::new(RefCell::new(None));
    let result = temporary.clone();
    main_window::edit_opened_document(move |file| {
        std::fs::write(file, b"keep this copy").unwrap();
        *result.borrow_mut() = Some(file.to_path_buf());
    });
    ui.invoke_open_entry(0);
    let w = ui.as_weak();
    wait_until("the option to keep the temporary copy", move || {
        w.unwrap().get_edit_save_asked()
    });
    ui.invoke_keep_edit();
    assert_eq!(std::fs::read(path).unwrap(), after_save);
    let edited = temporary.borrow_mut().take().unwrap();
    assert_eq!(std::fs::read(&edited).unwrap(), b"keep this copy");
    std::fs::remove_dir_all(edited.parent().unwrap().parent().unwrap()).unwrap();
    ui.hide().unwrap();
}
