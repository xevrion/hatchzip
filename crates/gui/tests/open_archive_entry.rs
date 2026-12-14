//! Drives opening with the real window and synthetic fixtures, without a native viewer.

use std::cell::Cell;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hatchzip_gui::backend::Drops;
use hatchzip_gui::settings::Settings;
use hatchzip_gui::{MainWindow, Phase, Screen, main_window};
use i_slint_backend_testing::{ElementHandle, TestingBackend, TestingBackendOptions};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, Timer, TimerMode};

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

fn click(ui: &MainWindow, label: &str) {
    let target = ElementHandle::find_by_accessible_label(ui, label)
        .next()
        .unwrap_or_else(|| panic!("missing control: {label}"));
    let p = target.absolute_position();
    let s = target.size();
    let position = LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0);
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
}

// A one-pixel RGB PNG generated for this test.
const PHOTO: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0,
    0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 96, 248, 207, 0, 0, 2, 2,
    1, 0, 123, 9, 129, 120, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

#[test]
fn readonly_copies_survive_switching_archives_and_extracting_until_quit() {
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: true,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    drop(MainWindow::new().unwrap());
    slint::select_bundled_translation("en").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("example.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    for (name, bytes) in [
        ("manual.txt", b"HatchZip sample notes\n".as_slice()),
        ("other.txt", b"Unselected sample notes\n"),
        ("photo.png", PHOTO),
    ] {
        zip.start_file(name, options).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();
    let original = fs::read(&archive).unwrap();

    let drops = Drops::default();
    let ui = main_window::build(
        Some(archive.clone()),
        &drops,
        Settings {
            keep_free: 0,
            keep_archive: true,
            ..Settings::default()
        },
        None,
    )
    .unwrap();
    let w = ui.as_weak();
    wait_until("the archive to open", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_plan().ready
    });
    assert_eq!(ui.get_entries().row_count(), 3);

    let paths = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    for trigger in 0..3 {
        let launched = paths.clone();
        main_window::watch_opened_entry(move |file| {
            let (name, expected) = if trigger == 2 {
                ("photo.png", PHOTO)
            } else {
                ("manual.txt", b"HatchZip sample notes\n".as_slice())
            };
            assert_eq!(file.file_name().unwrap(), name);
            assert_eq!(fs::read(file)?, expected);
            assert!(fs::metadata(file)?.permissions().readonly());
            assert_eq!(fs::read_dir(file.parent().unwrap())?.count(), 1);
            launched.lock().unwrap().push(file.to_path_buf());
            Ok(())
        });
        match trigger {
            0 => click(&ui, "Open from archive…"),
            1 => {
                ElementHandle::find_by_accessible_label(&ui, "manual.txt")
                    .next()
                    .unwrap()
                    .invoke_accessible_default_action();
                ui.window().dispatch_event(WindowEvent::KeyPressed {
                    text: Key::Return.into(),
                });
            }
            2 => {
                click(&ui, "photo.png");
                click(&ui, "photo.png");
            }
            _ => unreachable!(),
        }
        let launched = paths.clone();
        let w = ui.as_weak();
        wait_until("the copy to be opened with the launcher stub", move || {
            !w.unwrap().get_open_entry_preparing() && launched.lock().unwrap().len() == trigger + 1
        });
        assert_eq!(fs::read(&archive).unwrap(), original);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    let opened = paths.lock().unwrap().clone();
    assert!(opened.iter().all(|path| path.is_file()));
    assert_eq!(opened[0], opened[1], "reopening reuses the same copy");

    let next = dir.path().join("next.zip");
    let next_bytes = b"The second archive uses the same name for a different manual.\n";
    let mut zip = zip::ZipWriter::new(fs::File::create(&next).unwrap());
    zip.start_file("manual.txt", options).unwrap();
    zip.write_all(next_bytes).unwrap();
    zip.finish().unwrap();
    let next_original = fs::read(&next).unwrap();
    (drops.on_drop.borrow().as_ref().unwrap())(next.clone());
    assert!(opened.iter().all(|path| path.exists()));
    let w = ui.as_weak();
    wait_until("the next archive to open", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Opened && ui.get_archive_name().as_str() == "next.zip"
    });

    let failure_path = Arc::new(Mutex::new(None));
    let failed = failure_path.clone();
    main_window::watch_opened_entry(move |file| {
        *failed.lock().unwrap() = Some(file.to_path_buf());
        anyhow::bail!("simulated default app failure")
    });
    ui.invoke_open_entry(0);
    let w = ui.as_weak();
    let failed = failure_path.clone();
    wait_until("the failed launch to finish", move || {
        !w.unwrap().get_open_entry_preparing() && failed.lock().unwrap().is_some()
    });
    assert!(!failure_path.lock().unwrap().as_ref().unwrap().exists());

    let last_path = Arc::new(Mutex::new(None));
    let observed = last_path.clone();
    main_window::watch_opened_entry(move |file| {
        assert_eq!(fs::read(file)?, next_bytes);
        *observed.lock().unwrap() = Some(file.to_path_buf());
        Ok(())
    });
    ui.invoke_open_entry(0);
    let w = ui.as_weak();
    let observed = last_path.clone();
    wait_until("the new copy to open", move || {
        !w.unwrap().get_open_entry_preparing() && observed.lock().unwrap().is_some()
    });
    let last_path = last_path.lock().unwrap().take().unwrap();
    assert_ne!(last_path, opened[0]);

    let w = ui.as_weak();
    wait_until("the extraction plan", move || w.unwrap().get_plan().ready);
    ui.invoke_extract();
    assert!(last_path.exists());
    let w = ui.as_weak();
    wait_until("extraction to finish", move || {
        w.unwrap().get_task().phase == Phase::Done
    });
    assert_eq!(
        fs::read(dir.path().join("next/manual.txt")).unwrap(),
        next_bytes
    );
    assert_eq!(fs::read(&next).unwrap(), next_original);
    assert_eq!(fs::read(&last_path).unwrap(), next_bytes);
    assert_eq!(fs::read(&opened[0]).unwrap(), b"HatchZip sample notes\n");
    assert_eq!(fs::read(&opened[2]).unwrap(), PHOTO);

    (drops.on_drop.borrow().as_ref().unwrap())(next);
    let w = ui.as_weak();
    wait_until("the second archive to reopen", move || {
        w.unwrap().get_screen() == Screen::Opened
    });
    let (started, in_flight) = channel();
    let (allow_finish, finish) = channel();
    main_window::watch_opened_entry(move |file| {
        started.send(file.to_path_buf())?;
        finish.recv_timeout(Duration::from_secs(10))?;
        Ok(())
    });
    ui.invoke_open_entry(0);
    let pending = in_flight.recv_timeout(Duration::from_secs(5)).unwrap();
    ui.invoke_quit();
    assert!(!last_path.exists());
    assert!(opened.iter().all(|path| !path.exists()));
    allow_finish.send(()).unwrap();
    wait_until("the in-flight copy to be cleaned up", move || {
        !pending.exists()
    });
    assert_eq!(fs::read(&archive).unwrap(), original);
    ui.hide().unwrap();
}
