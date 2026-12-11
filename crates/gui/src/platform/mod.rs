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

pub(crate) const RUN_ARCHIVE_PROGRAMS: bool = cfg!(windows);

#[cfg(not(windows))]
pub(crate) fn open_archive_entry(
    _archive: &std::path::Path,
    file: &std::path::Path,
    kind: crate::run_archive::FileType,
) -> anyhow::Result<crate::run_archive::Launch> {
    use crate::run_archive::{FileType, Launch};
    use anyhow::Context;
    if kind != FileType::Document {
        anyhow::bail!("running Windows programs is only available on Windows");
    }
    open::that(file).with_context(|| format!("opening {}", file.display()))?;
    Ok(Launch::Untracked)
}

#[cfg(not(windows))]
pub(crate) fn mark_replacement(
    _original: &std::path::Path,
    _replacement: &std::path::Path,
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
