//! Everything in the app that differs between operating systems. Each file
//! provides the same items; nothing outside this module may use
//! `cfg(target_os)`.

/// The page that lists every file of the newest release. The app opens it
/// when it cannot tell which file the running install needs.
pub const RELEASES: &str = "https://github.com/xevrion/hatchzip/releases/latest";

/// The newest build of one file of that release, straight from its download
/// link.
pub fn download_url(asset: &str) -> String {
    format!("{RELEASES}/download/{asset}")
}

/// Preview files are user-readable, never executable, and not writable.
pub(crate) fn mark_preview_readonly(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::Permissions::from_mode(0o400)
    };
    #[cfg(windows)]
    let permissions = {
        let mut permissions = path.metadata()?.permissions();
        permissions.set_readonly(true);
        permissions
    };
    std::fs::set_permissions(path, permissions)
}

/// TempDir removes the enclosing directory after the staged copy goes away.
pub(crate) fn remove_preview_file(path: &std::path::Path) {
    #[cfg(windows)]
    if let Ok(meta) = path.metadata() {
        let readonly = meta.permissions();
        let mut writable = readonly.clone();
        writable.set_readonly(false);
        if std::fs::set_permissions(path, writable).is_ok() && std::fs::remove_file(path).is_err() {
            let _ = std::fs::set_permissions(path, readonly);
        }
    }
    #[cfg(unix)]
    let _ = std::fs::remove_file(path);
}

pub(crate) fn new_preview_dir() -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("hatchzip-preview-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

#[cfg(not(windows))]
pub(crate) fn open_preview(path: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::Context;
    open::that_detached(path).context("opening the preview in its default app")
}

#[cfg(not(windows))]
pub(crate) fn copy_download_mark(
    _archive: &std::path::Path,
    _entry: &std::path::Path,
) -> anyhow::Result<()> {
    Ok(())
}

// Each variant is used by a different platform module.
#[allow(dead_code)]
pub enum ShellMenuName {
    Explorer,
    Finder,
    Files,
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
compile_error!("hatchzip-gui has no platform module for this system yet; add one in src/platform/");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_download_link_names_the_file_under_the_latest_release() {
        assert_eq!(
            download_url("HatchZip-x64.msi"),
            "https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x64.msi"
        );
    }
}
