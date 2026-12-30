//! A split archive whose later parts are in another folder, opened in the
//! main window without a display: a `.zip.001` set, whose names don't say
//! how many parts it has, and a native split ZIP (`.z01` ... `.zip`). The
//! window asks for the part it can't find, uses the one picked, frees every
//! part where it is, and a cancelled prompt leaves every file as it was.
//!
//! The backend can be installed once per process, so this is one test.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use hatchzip_core::session::{self, Output, State};
use hatchzip_gui::backend::Drops;
use hatchzip_gui::settings::Settings;
use hatchzip_gui::{MainWindow, Mode, Phase, Screen, main_window};
use i_slint_backend_testing::{ElementHandle, TestingBackend, TestingBackendOptions};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalSize, Timer, TimerMode};

type Files = BTreeMap<String, Vec<u8>>;

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn files() -> Files {
    let mut files = Files::new();
    for i in 0..4 {
        files.insert(format!("game/data/block{i}.pak"), noise(70_000, i + 1));
    }
    files.insert("game/readme.txt".into(), b"read me\n".repeat(500));
    files
}

/// A ZIP of `files`, stored, so its parts are as large as the files.
fn zip_bytes(files: &Files) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let stored =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, data) in files {
        w.start_file(name.as_str(), stored).unwrap();
        w.write_all(data).unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// `a/game.zip.001` and `.002`, and `b/game.zip.003` and `.004`.
fn numbered_set(root: &Path) -> (PathBuf, Vec<PathBuf>) {
    let (a, b) = (root.join("a"), root.join("b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let bytes = zip_bytes(&files());
    let parts: Vec<PathBuf> = bytes
        .chunks(bytes.len().div_ceil(4))
        .enumerate()
        .map(|(i, chunk)| {
            let path = if i < 2 { &a } else { &b }.join(format!("game.zip.{:03}", i + 1));
            std::fs::write(&path, chunk).unwrap();
            path
        })
        .collect();
    assert_eq!(parts.len(), 4);
    (parts[0].clone(), parts)
}

/// `a/game.7z.001` and `.002`, and `b/game.7z.003` and `.004`: a 7z with a
/// block for each file, cut into four.
fn sevenz_set(root: &Path) -> (PathBuf, Vec<PathBuf>) {
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter};

    let (a, b) = (root.join("a"), root.join("b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let mut w = ArchiveWriter::new(std::io::Cursor::new(Vec::new())).unwrap();
    for (name, data) in &files() {
        w.push_archive_entry(ArchiveEntry::new_file(name), Some(data.as_slice()))
            .unwrap();
    }
    let bytes = w.finish().unwrap().into_inner();
    let parts: Vec<PathBuf> = bytes
        .chunks(bytes.len().div_ceil(4))
        .enumerate()
        .map(|(i, chunk)| {
            let path = if i < 2 { &a } else { &b }.join(format!("game.7z.{:03}", i + 1));
            std::fs::write(&path, chunk).unwrap();
            path
        })
        .collect();
    assert_eq!(parts.len(), 4);
    (parts[0].clone(), parts)
}

/// `a/game.z01`, and every later segment, the `.zip` too, in `b`: a native
/// split ZIP cut at every local header and at the central directory.
fn split_zip(root: &Path) -> (PathBuf, Vec<PathBuf>) {
    let u16_at = |b: &[u8], i: usize| usize::from(u16::from_le_bytes([b[i], b[i + 1]]));
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize;
    let (a, b) = (root.join("a"), root.join("b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let zip = zip_bytes(&files());
    let eocd = zip.len() - 22;
    assert_eq!(u32_at(&zip, eocd), 0x0605_4b50);
    let (count, cd_at) = (u16_at(&zip, eocd + 10), u32_at(&zip, eocd + 16));
    let mut records = Vec::new();
    let mut at = cd_at;
    for _ in 0..count {
        let len = 46 + u16_at(&zip, at + 28) + u16_at(&zip, at + 30) + u16_at(&zip, at + 32);
        records.push((zip[at..at + len].to_vec(), u32_at(&zip, at + 42)));
        at += len;
    }
    // A segment starts at every local header and at the central directory.
    let mut starts: Vec<usize> = records.iter().map(|(_, h)| *h).collect();
    starts.push(cd_at);
    starts.sort_unstable();
    let place = |p: usize| {
        let d = starts.partition_point(|&x| x <= p) - 1;
        (d, p - starts[d])
    };
    let mut joined = zip[..cd_at].to_vec();
    let mut cd_size = 0;
    for (record, header) in &records {
        let (disk, off) = place(*header);
        let mut r = record.clone();
        r[34..36].copy_from_slice(&(disk as u16).to_le_bytes());
        r[42..46].copy_from_slice(&(off as u32).to_le_bytes());
        cd_size += r.len();
        joined.extend(r);
    }
    let last = starts.len() - 1;
    joined.extend(0x0605_4b50u32.to_le_bytes());
    joined.extend((last as u16).to_le_bytes());
    joined.extend((last as u16).to_le_bytes());
    joined.extend((count as u16).to_le_bytes());
    joined.extend((count as u16).to_le_bytes());
    joined.extend((cd_size as u32).to_le_bytes());
    joined.extend(0u32.to_le_bytes());
    joined.extend(0u16.to_le_bytes());
    let n = starts.len();
    assert!(n >= 4, "{n} segments");
    let parts: Vec<PathBuf> = starts
        .iter()
        .enumerate()
        .map(|(i, &start)| {
            let end = starts.get(i + 1).copied().unwrap_or(joined.len());
            let name = if i + 1 == n {
                "game.zip".to_string()
            } else {
                format!("game.z{:02}", i + 1)
            };
            let path = if i == 0 { &a } else { &b }.join(name);
            std::fs::write(&path, &joined[start..end]).unwrap();
            path
        })
        .collect();
    (parts[0].clone(), parts)
}

fn tree(root: &Path) -> Files {
    fn visit(root: &Path, dir: &Path, out: &mut Files) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, out);
            } else {
                let rel = path.strip_prefix(root).unwrap().to_string_lossy();
                out.insert(rel.replace('\\', "/"), std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = Files::new();
    visit(root, root, &mut out);
    out
}

fn snapshot(parts: &[PathBuf]) -> Vec<(PathBuf, Vec<u8>)> {
    parts
        .iter()
        .map(|p| (p.clone(), std::fs::read(p).unwrap()))
        .collect()
}

fn assert_unchanged(before: &[(PathBuf, Vec<u8>)]) {
    for (path, data) in before {
        assert_eq!(&std::fs::read(path).unwrap(), data, "{}", path.display());
    }
}

/// Nothing named after the first part but the part itself: no journal, no
/// saved index.
fn assert_no_side_files(first: &Path) {
    let name = first.file_name().unwrap().to_string_lossy().into_owned();
    let side: Vec<_> = std::fs::read_dir(first.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(&name) && *n != name)
        .collect();
    assert!(side.is_empty(), "{side:?}");
}

fn wait_until(what: &str, done: impl Fn() -> bool + 'static) {
    let ok = Rc::new(Cell::new(false));
    let start = Instant::now();
    let timer = Timer::default();
    let o = ok.clone();
    timer.start(TimerMode::Repeated, Duration::from_millis(5), move || {
        if done() {
            o.set(true);
            slint::quit_event_loop().expect("quitting the event loop");
        } else if start.elapsed() > Duration::from_secs(60) {
            slint::quit_event_loop().expect("quitting the event loop");
        }
    });
    while !ok.get() && start.elapsed() <= Duration::from_secs(60) {
        slint::run_event_loop().unwrap();
    }
    assert!(ok.get(), "timed out waiting for {what}");
}

fn click(ui: &MainWindow, label: &str) {
    ui.window().take_snapshot().expect("rendering the window");
    let element = ElementHandle::find_by_accessible_label(ui, label)
        .next()
        .unwrap_or_else(|| panic!("no control labelled {label:?}"));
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
}

fn window() -> (MainWindow, Drops) {
    let drops = Drops::default();
    let settings = Settings {
        keep_free: 0,
        safety_note_shown: true,
        ..Settings::default()
    };
    let ui = main_window::build(None, &drops, settings, None).unwrap();
    ui.window().set_size(LogicalSize::new(980.0, 660.0));
    (ui, drops)
}

fn drop_on(drops: &Drops, path: &Path) {
    (drops.on_drop.borrow().as_ref().unwrap())(path.to_path_buf());
}

/// Answers the prompt with the file of the name asked for in `folder`, and
/// records the names asked for.
fn pick_from(folder: &Path) -> Rc<RefCell<Vec<String>>> {
    let asked = Rc::new(RefCell::new(Vec::new()));
    let (seen, folder) = (asked.clone(), folder.to_path_buf());
    main_window::answer_part_picker(move |expected| {
        let name = expected.file_name().unwrap();
        seen.borrow_mut().push(name.to_string_lossy().into_owned());
        Some(folder.join(name)).filter(|p| p.is_file())
    });
    asked
}

/// One set: the prompt cancelled, then answered and the set extracted in
/// place. `asked` is the part the window has to ask for, `refused` what
/// its error says once the prompt is cancelled, and `why` what the engine's
/// detail under it says, if there is one.
fn flow(
    build: fn(&Path) -> (PathBuf, Vec<PathBuf>),
    asked: &str,
    refused: &str,
    why: Option<&str>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let (first, parts) = build(tmp.path());
    let before = snapshot(&parts);
    let (ui, drops) = window();

    let cancelled = Rc::new(RefCell::new(Vec::new()));
    let seen = cancelled.clone();
    main_window::answer_part_picker(move |expected| {
        let name = expected.file_name().unwrap().to_string_lossy();
        seen.borrow_mut().push(name.into_owned());
        None
    });
    drop_on(&drops, &first);
    let w = ui.as_weak();
    wait_until("the cancelled part prompt", move || {
        matches!(w.unwrap().get_screen(), Screen::Error | Screen::Opened)
    });
    assert_eq!(ui.get_screen(), Screen::Error);
    assert_eq!(*cancelled.borrow(), [asked]);
    assert_eq!(ui.get_error_text(), refused);
    assert_eq!(ui.get_can_recover(), asked == "game.zip.003");
    let detail = ui.get_error_detail();
    match why {
        Some(why) => {
            assert!(detail.contains(why), "{detail}");
            // The command line's advice is no use in the window.
            assert!(!detail.contains("give the path"), "{detail}");
        }
        None => assert_eq!(detail, ""),
    }
    assert_unchanged(&before);
    assert_no_side_files(&first);

    let b = tmp.path().join("b");
    let requests = pick_from(&b);
    drop_on(&drops, &first);
    let w = ui.as_weak();
    wait_until("the set with its picked part", move || {
        let ui = w.unwrap();
        matches!(ui.get_screen(), Screen::Error)
            || (ui.get_screen() == Screen::Opened && ui.get_plan().ready)
    });
    assert_eq!(ui.get_screen(), Screen::Opened, "{}", ui.get_error_text());
    assert_eq!(*requests.borrow(), [asked]);
    assert_eq!(ui.get_mode(), Mode::Fresh);
    assert!(ui.get_relocated_parts());
    assert!(ui.get_plan().fits, "{:?}", ui.get_plan());
    assert_unchanged(&before);

    // Test reads the set through the picked part and changes nothing.
    click(&ui, "Test");
    let w = ui.as_weak();
    wait_until("the test", move || {
        matches!(w.unwrap().get_task().phase, Phase::Done | Phase::Failed)
    });
    assert_eq!(ui.get_task().phase, Phase::Done, "{:?}", ui.get_task());
    assert_eq!(*requests.borrow(), [asked], "Test asked again");
    assert_unchanged(&before);
    ui.invoke_back();

    let output = PathBuf::from(ui.get_output().as_str());
    click(&ui, "Extract");
    let w = ui.as_weak();
    wait_until("the extraction", move || {
        matches!(w.unwrap().get_task().phase, Phase::Done | Phase::Failed)
    });
    assert_eq!(ui.get_task().phase, Phase::Done, "{:?}", ui.get_task());
    assert_eq!(tree(&output), files());
    for part in &parts {
        assert!(!part.exists(), "{} should be freed", part.display());
    }
    assert_no_side_files(&first);
    ui.hide().unwrap();
}

/// A part with the set's name past where the archive ends is refused, not
/// extracted and deleted with the rest, and the window does not ask for
/// the part after it.
fn stray_flow() {
    let tmp = tempfile::tempdir().unwrap();
    let (first, mut parts) = numbered_set(tmp.path());
    let stray = tmp.path().join("b/game.zip.005");
    std::fs::write(&stray, b"stale-data").unwrap();
    parts.push(stray);
    let before = snapshot(&parts);
    let (ui, drops) = window();
    let requests = pick_from(&tmp.path().join("b"));
    drop_on(&drops, &first);
    let w = ui.as_weak();
    wait_until("the refused stray part", move || {
        matches!(w.unwrap().get_screen(), Screen::Error | Screen::Opened)
    });
    assert_eq!(ui.get_screen(), Screen::Error);
    assert_eq!(*requests.borrow(), ["game.zip.003"]);
    assert!(
        ui.get_error_text()
            .contains("game.zip.005 is named as a part of"),
        "{}",
        ui.get_error_text()
    );
    assert_unchanged(&before);
    assert_no_side_files(&first);
    ui.hide().unwrap();
}

/// A part picked for the set that belongs to another archive of the same
/// name: the set does not read whole, and the prompt for the part after it
/// is cancelled. Opening the set again asks for that part afresh instead of
/// keeping the wrong one and blaming the next.
fn wrong_pick_flow() {
    let tmp = tempfile::tempdir().unwrap();
    let (first, parts) = numbered_set(tmp.path());
    let other = tmp.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let mut decoy_files = Files::new();
    decoy_files.insert("other/file.bin".into(), noise(300_000, 99));
    let decoy_bytes = zip_bytes(&decoy_files);
    let decoy = other.join("game.zip.003");
    std::fs::write(&decoy, &decoy_bytes[..decoy_bytes.len() / 2]).unwrap();
    let mut all = parts.clone();
    all.push(decoy.clone());
    let before = snapshot(&all);
    let (ui, drops) = window();

    let asked = Rc::new(RefCell::new(Vec::new()));
    let seen = asked.clone();
    main_window::answer_part_picker(move |expected| {
        let name = expected.file_name().unwrap().to_string_lossy().into_owned();
        let answer = (name == "game.zip.003").then(|| decoy.clone());
        seen.borrow_mut().push(name);
        answer
    });
    drop_on(&drops, &first);
    let w = ui.as_weak();
    wait_until("the set with a wrong part", move || {
        matches!(w.unwrap().get_screen(), Screen::Error | Screen::Opened)
    });
    assert_eq!(ui.get_screen(), Screen::Error);
    assert_eq!(*asked.borrow(), ["game.zip.003", "game.zip.004"]);
    assert!(!ui.get_can_recover());
    assert_unchanged(&before);
    assert_no_side_files(&first);

    let requests = pick_from(&tmp.path().join("b"));
    drop_on(&drops, &first);
    let w = ui.as_weak();
    wait_until("the set with the right part", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Error
            || (ui.get_screen() == Screen::Opened && ui.get_plan().ready)
    });
    assert_eq!(ui.get_screen(), Screen::Opened, "{}", ui.get_error_text());
    assert_eq!(
        *requests.borrow(),
        ["game.zip.003"],
        "the wrong pick was kept"
    );
    assert_unchanged(&before);
    ui.hide().unwrap();
}

/// One file given for two parts: the second prompt names another part, so
/// the file is not taken for it, and nothing is touched.
fn one_file_for_two_parts_flow() {
    let tmp = tempfile::tempdir().unwrap();
    let (first, parts) = numbered_set(tmp.path());
    // `.004` in a third folder, so it is asked for after `.003`.
    let c = tmp.path().join("c");
    std::fs::create_dir(&c).unwrap();
    std::fs::rename(&parts[3], c.join("game.zip.004")).unwrap();
    let mut parts = parts;
    parts[3] = c.join("game.zip.004");
    let before = snapshot(&parts);
    let (ui, drops) = window();

    let asked = Rc::new(RefCell::new(Vec::new()));
    let (seen, third) = (asked.clone(), parts[2].clone());
    main_window::answer_part_picker(move |expected| {
        seen.borrow_mut()
            .push(expected.file_name().unwrap().to_string_lossy().into_owned());
        Some(third.clone())
    });
    drop_on(&drops, &first);
    let w = ui.as_weak();
    wait_until("the refused second pick", move || {
        matches!(w.unwrap().get_screen(), Screen::Error | Screen::Opened)
    });
    assert_eq!(ui.get_screen(), Screen::Error);
    assert_eq!(*asked.borrow(), ["game.zip.003", "game.zip.004"]);
    // A file was picked, so the window says it is the wrong one, not that
    // the part is still missing.
    assert_eq!(
        ui.get_error_text(),
        "The file game.zip.003 is not part game.zip.004. Reopen the archive and select that \
         part."
    );
    assert_eq!(ui.get_error_detail(), "");
    assert_unchanged(&before);
    assert_no_side_files(&first);
    ui.hide().unwrap();
}

/// A part picked with its name in another case stands for it where names
/// ignore case (Windows, macOS), in the window and in the engine alike, and
/// is not taken where they don't (Linux). Where it is taken, a run started
/// on it records it under the set's own spelling, and goes on from there.
fn other_case_flow() {
    let tmp = tempfile::tempdir().unwrap();
    let (first, parts) = numbered_set(tmp.path());
    let picked = tmp.path().join("b/GAME.ZIP.003");
    std::fs::rename(&parts[2], &picked).unwrap();
    // What the filesystem says, not what the code under test thinks.
    let folds = parts[2].exists();
    let (ui, drops) = window();
    let answer = picked.clone();
    main_window::answer_part_picker(move |_| Some(answer.clone()));
    drop_on(&drops, &first);
    let w = ui.as_weak();
    wait_until("the set with a part in another case", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Error
            || (ui.get_screen() == Screen::Opened && ui.get_plan().ready)
    });
    let expected = if folds { Screen::Opened } else { Screen::Error };
    assert_eq!(ui.get_screen(), expected, "{}", ui.get_error_text());
    assert_no_side_files(&first);
    ui.hide().unwrap();
    if !folds {
        return;
    }

    // A run started on the pick and stopped before its first batch.
    let out = tmp.path().join("out");
    let (_, paths) = session::locate(&first).unwrap();
    let State::Fresh(job, output) = session::open_in_place_volumes(
        &paths,
        std::slice::from_ref(&picked),
        Output::Named(out.clone()),
        None,
        &Default::default(),
    )
    .unwrap() else {
        panic!("expected a fresh run");
    };
    drop(session::begin(&job, &paths, output, false, None).unwrap());
    drop(job);
    let (journal, _) = hatchzip_core::journal::Journal::load(&paths).unwrap();
    let names: Vec<_> = journal
        .parts
        .iter()
        .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        [
            "game.zip.001",
            "game.zip.002",
            "game.zip.003",
            "game.zip.004"
        ]
    );

    let (ui, drops) = window();
    let requests = pick_from(&tmp.path().join("b"));
    drop_on(&drops, &first);
    let w = ui.as_weak();
    wait_until(
        "the resume of the run on a part in another case",
        move || {
            let ui = w.unwrap();
            ui.get_screen() == Screen::Error
                || (ui.get_mode() == Mode::Resume && ui.get_plan().ready)
        },
    );
    assert_eq!(ui.get_screen(), Screen::Opened, "{}", ui.get_error_text());
    assert!(requests.borrow().is_empty(), "{:?}", requests.borrow());
    click(&ui, "Resume extraction");
    let w = ui.as_weak();
    wait_until("the resumed extraction", move || {
        matches!(w.unwrap().get_task().phase, Phase::Done | Phase::Failed)
    });
    assert_eq!(ui.get_task().phase, Phase::Done, "{:?}", ui.get_task());
    assert_eq!(tree(&out), files());
    assert!(!picked.exists());
    for part in &parts {
        assert!(!part.exists(), "{} should be freed", part.display());
    }
    assert_no_side_files(&first);
    ui.hide().unwrap();
}

/// A compressed tar set that does not read whole is not asked about: its
/// parts can only be extracted from one folder, and the window says so.
fn compressed_tar_flow() {
    let tmp = tempfile::tempdir().unwrap();
    let first = tmp.path().join("game.tar.gz.001");
    // A gzip stream of one stored deflate block that is not the last, so
    // the stream is cut short where this part ends.
    let mut bytes = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    let block = vec![0u8; 1024];
    let len = block.len() as u16;
    bytes.push(0);
    bytes.extend(len.to_le_bytes());
    bytes.extend((!len).to_le_bytes());
    bytes.extend(&block);
    std::fs::write(&first, &bytes).unwrap();
    let before = snapshot(std::slice::from_ref(&first));
    let (ui, drops) = window();
    let requests = pick_from(tmp.path());
    drop_on(&drops, &first);
    let w = ui.as_weak();
    wait_until("the refused compressed tar", move || {
        matches!(w.unwrap().get_screen(), Screen::Error | Screen::Opened)
    });
    assert_eq!(ui.get_screen(), Screen::Error);
    assert!(requests.borrow().is_empty(), "{:?}", requests.borrow());
    assert!(
        ui.get_error_text()
            .contains("is a compressed tar, whose parts can only be extracted from one folder"),
        "{}",
        ui.get_error_text()
    );
    assert_unchanged(&before);
    ui.hide().unwrap();
}

/// A complete set that does not open for a reason other than missing data
/// (here two entries that need one path as a file and as a folder) is
/// refused as it is: no part is asked for, since none is missing.
fn complete_set_refused_flow() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    std::fs::create_dir_all(&a).unwrap();
    let mut clash = files();
    clash.insert("game".into(), b"a file where a folder is".to_vec());
    let bytes = zip_bytes(&clash);
    let parts: Vec<PathBuf> = bytes
        .chunks(bytes.len().div_ceil(4))
        .enumerate()
        .map(|(i, chunk)| {
            let path = a.join(format!("game.zip.{:03}", i + 1));
            std::fs::write(&path, chunk).unwrap();
            path
        })
        .collect();
    let before = snapshot(&parts);
    let (ui, drops) = window();
    let requests = pick_from(tmp.path());
    drop_on(&drops, &parts[0]);
    let w = ui.as_weak();
    wait_until("the refused complete set", move || {
        matches!(w.unwrap().get_screen(), Screen::Error | Screen::Opened)
    });
    assert_eq!(ui.get_screen(), Screen::Error);
    assert!(requests.borrow().is_empty(), "{:?}", requests.borrow());
    assert_eq!(ui.get_error_detail(), "");
    assert_unchanged(&before);
    ui.hide().unwrap();
}

/// A file named like the first part of a set that is no archive at all is
/// refused as it was, with no part asked for.
fn not_an_archive_flow() {
    let tmp = tempfile::tempdir().unwrap();
    let first = tmp.path().join("notes.txt.001");
    std::fs::write(&first, b"just some notes\n".repeat(100)).unwrap();
    let before = snapshot(std::slice::from_ref(&first));
    let (ui, drops) = window();
    let requests = pick_from(tmp.path());
    drop_on(&drops, &first);
    let w = ui.as_weak();
    wait_until("the refused file", move || {
        matches!(w.unwrap().get_screen(), Screen::Error | Screen::Opened)
    });
    assert_eq!(ui.get_screen(), Screen::Error);
    assert!(requests.borrow().is_empty(), "{:?}", requests.borrow());
    assert_eq!(ui.get_error_detail(), "");
    assert_unchanged(&before);
    ui.hide().unwrap();
}

/// A run on picked parts that stopped goes on with the parts where it found
/// them: opening the first part again asks for nothing. With `moved`, a
/// part still needed was moved to another folder since, and is asked for
/// and used there.
fn resume_flow(moved: bool) {
    resume_with(moved, "game.zip.004")
}

/// A paused run whose moved part is picked with its name in another case:
/// where the folder ignores case, the resume takes it once and goes on;
/// where it keeps case, the pick is not taken. Either way the window asks
/// once, never again and again for the same part.
fn resume_moved_other_case_flow() {
    resume_with(true, "GAME.ZIP.004")
}

fn resume_with(moved: bool, moved_name: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let (first, mut parts) = numbered_set(tmp.path());
    let out = tmp.path().join("out");
    let (_, paths) = session::locate(&first).unwrap();
    let State::Fresh(job, output) = session::open_in_place_volumes(
        &paths,
        &[parts[2].clone()],
        Output::Named(out.clone()),
        None,
        &Default::default(),
    )
    .unwrap() else {
        panic!("expected a fresh run");
    };
    drop(session::begin(&job, &paths, output, false, None).unwrap());
    drop(job);
    let answers = if moved {
        let c = tmp.path().join("c");
        std::fs::create_dir(&c).unwrap();
        std::fs::rename(&parts[3], c.join(moved_name)).unwrap();
        parts[3] = c.join(moved_name);
        c
    } else {
        tmp.path().join("b")
    };
    // What the filesystem says, not what the code under test thinks.
    let taken = !moved || answers.join("game.zip.004").exists();

    let (ui, drops) = window();
    let requests = Rc::new(RefCell::new(Vec::new()));
    let (seen, picked) = (requests.clone(), answers.join(moved_name));
    main_window::answer_part_picker(move |expected| {
        let mut seen = seen.borrow_mut();
        seen.push(expected.file_name().unwrap().to_string_lossy().into_owned());
        // Stop a prompt that keeps coming back, for the assertion to say so.
        (seen.len() <= 3)
            .then(|| picked.clone())
            .filter(|p| p.is_file())
    });
    drop_on(&drops, &first);
    let w = ui.as_weak();
    wait_until("the resume plan", move || {
        let ui = w.unwrap();
        ui.get_screen() == Screen::Error || (ui.get_mode() == Mode::Resume && ui.get_plan().ready)
    });
    if moved {
        assert_eq!(*requests.borrow(), ["game.zip.004"]);
    } else {
        assert!(requests.borrow().is_empty(), "{:?}", requests.borrow());
    }
    if !taken {
        assert_eq!(ui.get_screen(), Screen::Error);
        // The paused run is as it was.
        assert!(paths.exists());
        for part in &parts {
            assert!(part.exists(), "{}", part.display());
        }
        ui.hide().unwrap();
        return;
    }
    assert_eq!(ui.get_screen(), Screen::Opened, "{}", ui.get_error_text());
    click(&ui, "Resume extraction");
    let w = ui.as_weak();
    wait_until("the resumed extraction", move || {
        matches!(w.unwrap().get_task().phase, Phase::Done | Phase::Failed)
    });
    assert_eq!(ui.get_task().phase, Phase::Done, "{:?}", ui.get_task());
    assert_eq!(tree(&out), files());
    for part in &parts {
        assert!(!part.exists(), "{} should be freed", part.display());
    }
    assert_no_side_files(&first);
    ui.hide().unwrap();
}

#[test]
fn parts_in_another_folder() {
    let data = tempfile::tempdir().unwrap();
    // SAFETY: no other thread exists yet in this one-test binary.
    unsafe { std::env::set_var("HATCHZIP_STATE_DIR", data.path().join("state")) };
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        mock_time: false,
        threading: true,
        renderer_name: Some("software".into()),
    })))
    .unwrap();
    drop(MainWindow::new().unwrap());
    slint::select_bundled_translation("en").unwrap();

    // The set reads as ending early; the part after the last one found may
    // be elsewhere, and once cancelled the reason it did not open is shown.
    flow(
        numbered_set,
        "game.zip.003",
        "The archive does not read whole without part game.zip.003. If it has that part, \
         reopen the archive and select it.",
        Some("has no index"),
    );
    // The `.zip` holds the index, so it is known to be missing.
    flow(
        split_zip,
        "game.zip",
        "Part game.zip is still missing. Reopen the archive to try again.",
        None,
    );
    flow(
        sevenz_set,
        "game.7z.003",
        "The archive does not read whole without part game.7z.003. If it has that part, \
         reopen the archive and select it.",
        Some("7z archive"),
    );
    stray_flow();
    wrong_pick_flow();
    one_file_for_two_parts_flow();
    other_case_flow();
    not_an_archive_flow();
    complete_set_refused_flow();
    compressed_tar_flow();
    resume_flow(false);
    resume_flow(true);
    resume_moved_other_case_flow();
}
