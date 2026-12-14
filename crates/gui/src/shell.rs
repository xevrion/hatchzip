//! The right-click menu entries, always pointed at the running executable,
//! so an app moved or updated in place re-registers itself correctly.

use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

/// What the menu entries should run.
fn launcher() -> Result<PathBuf> {
    if let Some(appimage) = crate::platform::appimage() {
        return Ok(appimage);
    }
    std::env::current_exe().context("finding hatchzip-gui itself")
}

/// The sandbox this app runs in, if any. Inside a Flatpak or a snap the
/// entries would land in the sandbox's own data folder, which no file
/// manager reads, and point at a path that only exists inside it.
fn sandbox(var: impl Fn(&str) -> Option<OsString>) -> Option<&'static str> {
    let set = |name: &str| var(name).is_some_and(|v| !v.is_empty());
    if set("FLATPAK_ID") {
        Some("Flatpak")
    } else if set("SNAP") {
        Some("snap")
    } else {
        None
    }
}

/// Refuses inside a sandbox, where writing the entries would do nothing.
fn refuse_in_sandbox(var: impl Fn(&str) -> Option<OsString>) -> Result<()> {
    if let Some(kind) = sandbox(var) {
        bail!(
            "the {kind} version of HatchZip can't add to the file manager's right-click menu; \
             right-click an archive and choose Open with, then HatchZip"
        );
    }
    Ok(())
}

/// Returns a line for each place an entry was written.
pub fn register() -> Result<Vec<String>> {
    refuse_in_sandbox(|name| std::env::var_os(name))?;
    let dirs = hatchzip_shell::Dirs::current()?;
    hatchzip_shell::register(&dirs, &launcher()?)
}

/// Returns a line for each menu that was skipped.
pub fn unregister() -> Result<Vec<String>> {
    hatchzip_shell::unregister(&hatchzip_shell::Dirs::current()?)
}

/// Returns the lines for menus that were skipped, such as a Thunar file
/// HatchZip can't edit, so the switch can say so.
pub fn set_menu(on: bool) -> Result<Vec<String>> {
    if on {
        register().map(|places| {
            places
                .into_iter()
                .filter(|p| p.contains(": skipped, "))
                .collect()
        })
    } else {
        unregister()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn flatpak_refuses_and_points_at_open_with() {
        let var = env(&[("FLATPAK_ID", "io.github.xevrion.hatchzip")]);
        assert_eq!(sandbox(&var), Some("Flatpak"));
        let err = refuse_in_sandbox(var).unwrap_err().to_string();
        assert!(err.contains("Flatpak"), "{err}");
        assert!(err.contains("Open with"), "{err}");
    }

    #[test]
    fn snap_refuses_and_points_at_open_with() {
        let var = env(&[("SNAP", "/snap/hatchzip/42")]);
        assert_eq!(sandbox(&var), Some("snap"));
        let err = refuse_in_sandbox(var).unwrap_err().to_string();
        assert!(err.contains("snap"), "{err}");
        assert!(err.contains("Open with"), "{err}");
    }

    #[test]
    fn outside_a_sandbox_nothing_is_refused() {
        assert_eq!(sandbox(env(&[])), None);
        assert_eq!(sandbox(env(&[("FLATPAK_ID", ""), ("SNAP", "")])), None);
        assert!(refuse_in_sandbox(env(&[])).is_ok());
    }
}
