// A GUI app on Windows must not open a console window next to itself. This
// attribute can only live at the crate root, so it is the one `cfg(windows)`
// outside a platform module. Debug builds keep the console for their output.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::rc::Rc;

use anyhow::{Context, Result};
use clap::Parser;

use hatchzip_gui::args::{Args, Launch};
use hatchzip_gui::{APP_ID, backend, gather, locale, main_window, report, shell, task_window};

fn main() -> ExitCode {
    let launch = Args::parse().launch();
    let installer = matches!(launch, Launch::RegisterShell | Launch::UnregisterShell);
    match run(launch) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            report::report(&e, installer);
            ExitCode::FAILURE
        }
    }
}

fn run(launch: Launch) -> Result<()> {
    match launch {
        Launch::RegisterShell => {
            for place in shell::register()? {
                println!("{place}");
            }
            return Ok(());
        }
        Launch::UnregisterShell => {
            for skipped in shell::unregister()? {
                println!("{skipped}");
            }
            println!("Context menu entries removed.");
            return Ok(());
        }
        _ => {}
    }
    // Before anything else starts, so a process that only hands its archives
    // to the window already running for the same menu entry exits at once.
    let (launch, queue, stuck) = match launch {
        Launch::Task(task) => match gather::start(task) {
            gather::Started::Run(task, queue) => (Launch::Task(task), queue, false),
            gather::Started::Stuck(task) => (Launch::Task(task), None, true),
            gather::Started::HandedOff => return Ok(()),
        },
        other => (other, None, false),
    };
    // Checked before any window opens: the main window opens a file it is
    // given as an archive, and GNOME Files offers the folder entry on files
    // too.
    // With no folder among them, the window asks for one instead.
    let (launch, pick_pack) = match launch {
        Launch::Pack(folders) => match first_to_pack(folders)? {
            Some(first) => (Launch::Main(Some(first)), false),
            None => (Launch::Main(None), true),
        },
        other => (other, false),
    };
    let drops = Rc::new(backend::Drops::default());
    backend::select(drops.clone())?;
    slint::set_xdg_app_id(APP_ID)?;
    locale::follow_system();
    match launch {
        Launch::Main(archive) => main_window::run(archive, pick_pack, drops),
        Launch::Task(task) if stuck => task_window::not_handed_over(&task.archives),
        Launch::Task(task) => task_window::run(task, queue),
        Launch::RegisterShell | Launch::UnregisterShell | Launch::Pack(_) => {
            unreachable!("handled above")
        }
    }
}

/// The pack screen packs one folder, so every folder after the first gets
/// a window of its own, started here as `--pack <folder>`. Paths that are
/// not folders are left out.
fn first_to_pack(folders: Vec<PathBuf>) -> Result<Option<PathBuf>> {
    let mut folders = folders.into_iter().filter(|f| f.is_dir());
    let Some(first) = folders.next() else {
        return Ok(None);
    };
    let me = std::env::current_exe().context("finding hatchzip-gui itself")?;
    for folder in folders {
        Command::new(&me)
            .arg("--pack")
            .arg(&folder)
            .spawn()
            .with_context(|| format!("opening a window to pack {}", folder.display()))?;
    }
    Ok(Some(first))
}
