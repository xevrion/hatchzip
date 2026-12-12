//! The disk fills during a run: the task window says it waits for space and
//! how much, goes on by itself once that much is free, and can be paused
//! while it waits.
//!
//! A binary of its own, since the free space it fakes (`HATCHZIP_FREE_FILE`,
//! read by debug builds only) must be set before any thread starts. The file
//! is read on every look at the disk, so the test frees space by rewriting
//! it. `HATCHZIP_GUI_SHOTS=<dir>` saves the waiting state as a PNG.

use std::cell::Cell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use hatchzip_core::engine::Job;
use hatchzip_core::session;
use hatchzip_gui::args::{TaskArgs, TaskKind};
use hatchzip_gui::settings::Settings;
use hatchzip_gui::{Phase, TaskWindow, task_window};
use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
use slint::{ComponentHandle, Timer, TimerMode};

const ENTRIES: usize = 6;
const SIZE: usize = 300_000;

fn data(i: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15 ^ i as u64;
    (0..SIZE)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn name(i: usize) -> String {
    format!("Northwind/textures/pack{i:02}.pak")
}

/// Stored, so the archive is as big as what it holds.
fn make_zip(dir: &Path) -> PathBuf {
    let path = dir.join("Northwind-HD.zip");
    let mut w = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for i in 0..ENTRIES {
        w.start_file(name(i), opts).unwrap();
        w.write_all(&data(i)).unwrap();
    }
    w.finish().unwrap();
    path
}

/// An extraction into `out` that has started, as one that stopped before its
/// first batch leaves it, with a crashed batch's files at every entry's
/// path. The space check counts those as free, since the run deletes them
/// first; with the fake free space at 0 the run then finds no room for its
/// first entry and stops for space.
fn started(archive: &Path, out: &Path) {
    let job = Job::open(archive, false, None, Default::default()).unwrap();
    let (_, paths) = session::locate(archive).unwrap();
    session::begin(&job, &paths, out.to_path_buf(), false, None).unwrap();
    for i in 0..ENTRIES {
        let path = out.join(name(i));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0u8; SIZE]).unwrap();
    }
}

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
    while !ok.get() && start.elapsed() <= Duration::from_secs(30) {
        slint::run_event_loop().unwrap();
    }
    assert!(ok.get(), "timed out waiting for {what}");
}

fn shot(window: &slint::Window, name: &str) {
    let Some(dir) = std::env::var_os("HATCHZIP_GUI_SHOTS") else {
        return;
    };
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

/// Starts the task window on `archive`, resuming into `out`, and returns it
/// once it waits for space.
fn until_waiting(archive: &Path, out: &Path) -> TaskWindow {
    let args = TaskArgs {
        kind: TaskKind::ExtractFiles(Some(out.to_path_buf())),
        archives: vec![archive.to_path_buf()],
        keep_archive: false,
    };
    let settings = Settings {
        close_when_done: false,
        keep_free: 0,
        ..Settings::default()
    };
    let (ui, start) = task_window::build(args, settings).unwrap();
    start();
    let w = ui.as_weak();
    wait_until("the wait for space", move || {
        matches!(
            w.unwrap().get_task().phase,
            Phase::WaitingSpace | Phase::Done | Phase::Failed | Phase::NoSpace
        )
    });
    let task = ui.get_task();
    assert_eq!(task.phase, Phase::WaitingSpace, "{}", task.message);
    // At least the first entry's size is missing; nothing is free.
    assert!(missing_kb(&task.message) >= 300.0, "{}", task.message);
    assert!(archive.exists(), "nothing is lost while it waits");
    ui
}

/// The amount a waiting message asks for, in KB.
fn missing_kb(message: &str) -> f64 {
    let more = message
        .strip_prefix("Waiting for free space: free ")
        .and_then(|m| m.strip_suffix(" more to continue. Progress is saved."))
        .unwrap_or_else(|| panic!("{message}"));
    match more.strip_suffix(" KB") {
        Some(kb) => kb.parse().unwrap(),
        None => more
            .strip_suffix(" B")
            .map_or(f64::MAX, |b| b.parse::<f64>().unwrap() / 1000.0),
    }
}

fn assert_extracted(archive: &Path, out: &Path) {
    for i in 0..ENTRIES {
        assert_eq!(std::fs::read(out.join(name(i))).unwrap(), data(i), "{i}");
    }
    assert!(!archive.exists());
}

#[test]
fn a_full_disk_waits_and_resumes_by_itself() {
    let dir = tempfile::tempdir().unwrap();
    let free = dir.path().join("free");
    std::fs::write(&free, "0").unwrap();
    // SAFETY: no other thread exists yet in this one-test binary.
    unsafe {
        std::env::set_var("HATCHZIP_FREE_FILE", &free);
        std::env::set_var("HATCHZIP_WAIT_POLL_MS", "50");
    }
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: true,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    // The window follows the system language, and this flow reads English.
    drop(TaskWindow::new().unwrap());
    slint::select_bundled_translation("en").unwrap();

    // Freed while it waits: it goes on by itself and finishes.
    let (one, out) = (dir.path().join("one"), dir.path().join("one-out"));
    std::fs::create_dir(&one).unwrap();
    let archive = make_zip(&one);
    started(&archive, &out);
    let ui = until_waiting(&archive, &out);
    shot(ui.window(), "waiting-for-space");
    // Enough for the first entry, which is what the wait asked for, but
    // less than the resumed run's plan needs, as when something else takes
    // part of the space freed: it goes back to waiting, for the rest only.
    let job = Job::open(&archive, false, None, Default::default()).unwrap();
    let needed = session::plan(&job, &out, true, 0, false).unwrap().needed;
    drop(job);
    let some = SIZE as u64 + 8192;
    assert!(some < needed, "{some} {needed}");
    std::fs::write(&free, some.to_string()).unwrap();
    let w = ui.as_weak();
    wait_until("the second wait", move || {
        let task = w.unwrap().get_task();
        task.phase == Phase::WaitingSpace && missing_kb(&task.message) < 100.0
    });
    std::fs::write(&free, "1000000000000").unwrap();
    let w = ui.as_weak();
    wait_until("the extraction", move || {
        matches!(w.unwrap().get_task().phase, Phase::Done | Phase::Failed)
    });
    assert_eq!(
        ui.get_task().message,
        "All entries were extracted. The archive was removed."
    );
    assert_extracted(&archive, &out);
    ui.hide().unwrap();

    // Paused while it waits: the progress is kept, and resuming once there
    // is room finishes it.
    std::fs::write(&free, "0").unwrap();
    let (two, out) = (dir.path().join("two"), dir.path().join("two-out"));
    std::fs::create_dir(&two).unwrap();
    let archive = make_zip(&two);
    started(&archive, &out);
    let ui = until_waiting(&archive, &out);
    ui.invoke_pause();
    let w = ui.as_weak();
    wait_until("the pause", move || {
        w.unwrap().get_task().phase == Phase::Paused
    });
    assert!(
        ui.get_task().can_give_back,
        "a paused run can be given back"
    );
    assert!(
        session::locate(&archive).unwrap().1.exists(),
        "progress kept"
    );
    std::fs::write(&free, "1000000000000").unwrap();
    ui.invoke_resume();
    let w = ui.as_weak();
    wait_until("the resumed extraction", move || {
        matches!(w.unwrap().get_task().phase, Phase::Done | Phase::Failed)
    });
    assert_eq!(
        ui.get_task().phase,
        Phase::Done,
        "{}",
        ui.get_task().message
    );
    assert_extracted(&archive, &out);
    ui.hide().unwrap();

    // Cancelled while it waits: the window stops the wait through a pause,
    // so the archive and the progress are still there to resume.
    std::fs::write(&free, "0").unwrap();
    let (three, out) = (dir.path().join("three"), dir.path().join("three-out"));
    std::fs::create_dir(&three).unwrap();
    let archive = make_zip(&three);
    started(&archive, &out);
    let ui = until_waiting(&archive, &out);
    ui.invoke_dismiss();
    let w = ui.as_weak();
    wait_until("the cancel", move || {
        w.unwrap().get_task().phase == Phase::Paused
    });
    assert!(archive.exists());
    assert!(
        session::locate(&archive).unwrap().1.exists(),
        "progress kept"
    );
    ui.hide().unwrap();
}
