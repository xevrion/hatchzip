//! The main window on a disk with room for less than the one file a split
//! archive holds (#649): the plan says it does not fit, and says why, since
//! no part can be removed until that whole file is out.
//!
//! A binary of its own, since the free space it fakes (`HATCHZIP_FREE`,
//! read by debug builds only) must be set before any thread starts and
//! holds for the whole process. `HATCHZIP_GUI_SHOTS=<dir>` saves each
//! state as a PNG, as `tests/ui.rs` does.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use hatchzip_core::engine::Job;
use hatchzip_core::session;
use hatchzip_gui::backend::Drops;
use hatchzip_gui::settings::Settings;
use hatchzip_gui::{MainWindow, Palette, Screen, main_window};
use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
use slint::language::ColorScheme;
use slint::{ComponentHandle, LogicalSize, Timer, TimerMode};

const PARTS: usize = 21;

/// `Northwind.7z.001` to `.021`: one file that doesn't compress, cut into
/// 21 parts as a downloaded set is.
fn sevenz_set(dir: &Path) -> PathBuf {
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter};

    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let data: Vec<u8> = (0..4_000_000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    let mut w = ArchiveWriter::new(std::io::Cursor::new(Vec::new())).unwrap();
    w.push_archive_entry(
        ArchiveEntry::new_file("Northwind.iso"),
        Some(data.as_slice()),
    )
    .unwrap();
    let bytes = w.finish().unwrap().into_inner();
    let parts: Vec<PathBuf> = bytes
        .chunks(bytes.len().div_ceil(PARTS))
        .enumerate()
        .map(|(i, chunk)| {
            let path = dir.join(format!("Northwind.7z.{:03}", i + 1));
            std::fs::write(&path, chunk).unwrap();
            path
        })
        .collect();
    assert_eq!(parts.len(), PARTS);
    parts[0].clone()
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

#[test]
fn one_file_across_every_part_says_why_it_needs_room_for_all_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let archive = sevenz_set(dir.path());
    let needed = {
        let job = Job::open(&archive, false, None, Default::default()).unwrap();
        session::plan(&job, &dir.path().join("out"), false, 0, false)
            .unwrap()
            .in_place_needs
    };
    // SAFETY: no other thread exists yet in this one-test binary.
    unsafe { std::env::set_var("HATCHZIP_FREE", (needed / 2).to_string()) };
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: true,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    // The windows follow the system language, and this flow reads English
    // labels. Slint registers its bundled catalogs with the first component.
    drop(MainWindow::new().unwrap());
    slint::select_bundled_translation("en").unwrap();

    for (scheme, tag) in [(ColorScheme::Light, "light"), (ColorScheme::Dark, "dark")] {
        let drops = Drops::default();
        let settings = Settings {
            keep_free: 0,
            keep_archive: false,
            ..Settings::default()
        };
        let ui = main_window::build(Some(archive.clone()), &drops, settings, None).unwrap();
        ui.global::<Palette>().set_color_scheme(scheme);
        ui.window().set_size(LogicalSize::new(980.0, 660.0));
        let w = ui.as_weak();
        wait_until("the archive to open", move || {
            let ui = w.unwrap();
            ui.get_screen() == Screen::Opened && ui.get_plan().ready
        });
        let plan = ui.get_plan();
        assert!(!plan.keep_archive && !plan.fits);
        assert!(!plan.short.is_empty());
        assert!(!plan.note_file.is_empty(), "no reason given");
        assert_eq!(plan.note_file_parts, PARTS as i32);
        assert!(plan.note_file_whole);
        shot(ui.window(), &format!("{tag}-24-one-file-across-parts"));
        ui.hide().unwrap();
    }
}
