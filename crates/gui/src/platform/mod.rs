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

    #[test]
    fn a_download_link_names_the_file_under_the_latest_release() {
        assert_eq!(
            download_url("HatchZip-x64.msi"),
            "https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x64.msi"
        );
    }
}
