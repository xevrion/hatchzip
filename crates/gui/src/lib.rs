//! The HatchZip desktop app. The binary in `main.rs` only parses arguments
//! and picks a window; the windows are built here so the integration test
//! can drive them without a display.

pub mod args;
pub mod backend;
// build.rs uses it to embed the release notes; here it is only tested.
#[cfg(test)]
mod changelog;
mod drag;
mod entries;
pub mod gather;
pub mod locale;
pub mod main_window;
mod open_entry;
mod pack;
mod password;
mod platform;
mod progress;
mod recovery;
mod replace;
pub mod report;
mod runner;
pub mod settings;
mod settings_window;
pub mod shell;
mod task;
pub mod task_window;
mod text;
pub mod updater;
pub mod updates;
mod work;

slint::include_modules!();

/// The desktop file name packaging installs, which Wayland and X11 use to
/// match the window to its launcher entry and icon.
pub const APP_ID: &str = "io.github.xevrion.hatchzip";
