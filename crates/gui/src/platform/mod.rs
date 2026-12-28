//! Everything in the app that differs between operating systems. Each file
//! provides the same items; nothing outside this module may use
//! `cfg(target_os)`.

use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(crate) struct ClipboardFocusLost;

impl std::fmt::Display for ClipboardFocusLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("keyboard focus left the window before the copy finished")
    }
}

pub(crate) const LINUX_LOOK: bool = cfg!(target_os = "linux");

/// A variable font can expose different family names to DirectWrite and
/// the renderer. A missing family falls back to Arial on Windows.
#[cfg(any(windows, target_os = "linux"))]
fn installed_family(names: &[&'static str]) -> Option<&'static str> {
    let mut fonts = slint::fontique_012::shared_collection();
    names
        .iter()
        .copied()
        .find(|name| fonts.family_id(name).is_some())
}

#[cfg(not(windows))]
pub(crate) fn window_attributes(
    attrs: slint::winit_030::winit::window::WindowAttributes,
) -> slint::winit_030::winit::window::WindowAttributes {
    attrs
}

/// The queue and Show settings can create the config directory before
/// the first save. Keep it private whichever gets there first.
pub(crate) fn create_config_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(dir)
}

pub(crate) fn new_settings_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.write(true).create_new(true).open(path)
}

/// Each window has a separate Slint theme. Apply the same system reading
/// to each, even if the window was built before the portal replied.
pub(crate) fn init_motion<W: slint::ComponentHandle + 'static>(window: &W)
where
    for<'a> crate::Theme<'a>: slint::Global<'a, W>,
{
    let weak = window.as_weak();
    system_motion(move |reduced| {
        if let Some(ui) = weak.upgrade() {
            ui.global::<crate::Theme>()
                .set_system_reduce_motion(reduced);
        }
    });
}

/// The page that lists every file of the newest release. The app opens it
/// when it cannot tell which file the running install needs.
pub const RELEASES: &str = "https://github.com/xevrion/hatchzip/releases/latest";

/// The newest build of one file of that release, straight from its download
/// link.
pub fn download_url(asset: &str) -> String {
    format!("{RELEASES}/download/{asset}")
}

/// The update helper next to this program, in the downloads that carry it
/// (the setup, the MSI, the portable zip, the dmg and the AppImage), and
/// only for an install the person updates by hand: a Store or package
/// manager install leaves updates to them, even when the helper came along
/// (a Chocolatey or Homebrew install of the setup or the dmg).
pub fn updater() -> Option<PathBuf> {
    if update_channel() != Channel::Download {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let helper = exe
        .parent()?
        .join(format!("hatchzip-updater{}", std::env::consts::EXE_SUFFIX));
    helper.is_file().then_some(helper)
}

/// The release download that replaces this install, such as
/// `HatchZip-x64-setup.exe`, when the install can tell.
pub fn update_asset() -> Option<String> {
    update_url()
        .strip_prefix(&format!("{RELEASES}/download/"))
        .map(str::to_owned)
}

/// How this install gets newer versions, as far as cheap local checks can
/// tell: the folder it runs from, the environment and the package identity.
/// Nothing is asked of the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// A download replaced by hand. Check for updates opens the new file.
    Download,
    /// The Microsoft Store, which installs updates itself. Check for updates
    /// opens the app's Store page.
    // Only Windows has a Store build.
    #[allow(dead_code)]
    Store,
    /// A package manager. Check for updates shows its command; Flatpak and
    /// Snap also install updates on their own.
    Manager {
        name: &'static str,
        command: &'static str,
        updates_itself: bool,
    },
}

impl Channel {
    /// Installs that update without the person, which the reminder that
    /// this version is old leaves alone.
    pub fn updates_itself(self) -> bool {
        match self {
            Channel::Download => false,
            Channel::Store => true,
            Channel::Manager { updates_itself, .. } => updates_itself,
        }
    }
}

#[cfg(unix)]
pub(crate) fn remove_preview_dir(path: &Path) {
    if std::fs::remove_dir_all(path).is_ok() {
        return;
    }
    make_dirs_writable(path);
    let _ = std::fs::remove_dir_all(path);
}

#[cfg(unix)]
fn make_dirs_writable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;

    if let Ok(meta) = std::fs::symlink_metadata(dir) {
        if !meta.file_type().is_dir() {
            return;
        }
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700 {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700));
        }
    }
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            make_dirs_writable(&entry.path());
        }
    }
}

/// Moves `from` to `to` unless something is already at `to`, checked just
/// before the move: what a system or volume without a rename that refuses
/// an existing name can do.
fn rename_checked(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    // A dangling link counts as something there.
    if to.symlink_metadata().is_ok() {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    std::fs::rename(from, to)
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

    #[cfg(unix)]
    #[test]
    fn settings_are_private_from_creation() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("hatchzip");
        let path = dir.join("settings.json");
        let settings = crate::settings::Settings::default();
        settings.save_to(&settings, &path).unwrap();
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn remove_preview_dir_removes_readonly_directories() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("staged");
        let sub = root.join("readonly");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("file.txt"), b"hello").unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o555)).unwrap();

        remove_preview_dir(&root);
        assert!(!root.exists());
    }

    #[test]
    fn a_download_link_names_the_file_under_the_latest_release() {
        assert_eq!(
            download_url("HatchZip-x64.msi"),
            "https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x64.msi"
        );
    }
}
