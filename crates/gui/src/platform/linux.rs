use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The preview directory belongs to this user and the file is read-only.
pub(crate) fn new_preview_dir() -> std::io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;

    tempfile::Builder::new()
        .prefix(crate::open_entry::PREVIEW_PREFIX)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
}

pub(crate) fn mark_preview_readonly(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o400))
}

pub(crate) fn remove_preview_file(path: &Path) {
    let _ = std::fs::remove_file(path);
}

pub(crate) fn remove_preview_dir(path: &Path) {
    let _ = std::fs::remove_dir_all(path);
}

pub(crate) fn open_preview(path: &Path) -> anyhow::Result<()> {
    use anyhow::Context;

    open::that_detached(path).context("opening the preview in its default app")
}

pub(crate) fn copy_download_mark(_archive: &Path, _entry: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// Characters an entry name can't hold here. Only `/` and NUL are special,
/// and the path is already split on `/`, so `notes: 2024.txt` is a plain name.
pub(crate) const NAME_REFUSED_CHARS: &[char] = &[];

/// The settings switch, named after this system's file manager.
pub const SHELL_MENU_NAME: super::ShellMenuName = super::ShellMenuName::Files;

/// The file managers hatchzip-shell knows (Dolphin, GNOME Files, Nemo,
/// Thunar, Caja, PCManFM-Qt).
pub fn shell_menu() -> bool {
    true
}

/// Nothing registers the menu entries again when the app is updated, so
/// the app adds the ones a newer version has when it starts.
pub const REPAIRS_SHELL_MENU: bool = true;

/// Whether stderr reaches the user, or at least a terminal or log.
pub const HAS_CONSOLE: bool = true;

/// The menu bar is drawn inside the window here, so the content gets an
/// edge under it.
pub const IN_WINDOW_MENU: bool = true;

/// Let Slint pick its default renderer (FemtoVG) when SLINT_BACKEND is unset.
pub const DEFAULT_RENDERER: Option<&str> = None;

/// Help > Check for updates opens the new AppImage when the app runs from
/// one, since replacing that file is the update. A deb or rpm install
/// depends on the distribution, and no AppImage is published for Arm, so
/// those open the release page. The app itself never connects to the
/// network.
pub fn update_url() -> String {
    update_url_for(appimage().is_some(), cfg!(target_arch = "x86_64"))
}

/// The AppImage file this app runs from, if it runs from one. Inside an
/// AppImage the executable sits in a mount that disappears when the app
/// exits, so the right-click menu entries run this file instead.
pub fn appimage() -> Option<PathBuf> {
    let var = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .and_then(|v| std::fs::canonicalize(v).ok())
    };
    let exe = std::env::current_exe().and_then(std::fs::canonicalize).ok();
    let appimage = var("APPIMAGE")?;
    runs_from_appimage(Some(&appimage), var("APPDIR").as_deref(), exe.as_deref())
        .then_some(appimage)
}

/// A deb or rpm install started from a launcher that is itself an AppImage
/// inherits that launcher's `$APPIMAGE` and `$APPDIR`, so the variables
/// alone don't say this app is one. It is when the running executable is
/// the AppImage or sits inside the folder it was mounted or extracted to.
fn runs_from_appimage(appimage: Option<&Path>, appdir: Option<&Path>, exe: Option<&Path>) -> bool {
    let (Some(appimage), Some(exe)) = (appimage, exe) else {
        return false;
    };
    exe == appimage || appdir.is_some_and(|dir| exe.starts_with(dir))
}

fn update_url_for(appimage: bool, x86_64: bool) -> String {
    if appimage && x86_64 {
        super::download_url("HatchZip-x86_64.AppImage")
    } else {
        super::RELEASES.to_owned()
    }
}

/// fontconfig already picks a face with the script's glyphs and weights.
pub fn font_family(_language: &str) -> &'static str {
    ""
}

/// A path as the file manager shows it, which here is the path itself.
pub fn shown_path(path: &Path) -> String {
    path.display().to_string()
}

/// File managers hand over the whole selection at once (`%F`), so the queue
/// only has to take right-clicks made while a window is running.
pub const ONE_PROCESS_PER_FILE: bool = false;

/// The right-click queue's lock and job files, next to the settings, which
/// only this user can write.
pub fn queue_dir() -> Option<PathBuf> {
    Some(config_dir()?.join("queue"))
}

/// `$XDG_CONFIG_HOME/hatchzip`, or `~/.config/hatchzip`.
pub fn config_dir() -> Option<PathBuf> {
    config_dir_from(std::env::var_os("XDG_CONFIG_HOME"), std::env::home_dir())
}

/// The XDG base directory spec says a relative `XDG_CONFIG_HOME` is invalid
/// and must be ignored. Taken as is, it would put the settings under
/// whatever folder the app was started from.
fn config_dir_from(var: Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    let base = match var.map(PathBuf::from).filter(|p| p.is_absolute()) {
        Some(d) => d,
        None => home?.join(".config"),
    };
    Some(base.join("hatchzip"))
}

/// File managers pass the files as arguments here, so there is nothing to
/// listen for.
pub fn forward_opened_files(_on_open: impl Fn(PathBuf) + 'static) {}

/// Renames `from` to `to` unless something is at `to`. Only the Finder's
/// file promises need it, so the check before the move is enough here.
#[allow(dead_code)]
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    super::rename_checked(from, to)
}

/// winit has no way to start a drag from the window here, on X11 or
/// Wayland, so rows can't be dragged out; "Extract selected…" does it.
pub const DRAG_OUT: bool = false;

/// Nothing is dragged, so there is nothing to limit.
pub const DRAG_LIMIT: Option<u64> = None;

/// Never called while [`DRAG_OUT`] is false; starts nothing.
pub fn drag_out(_window: &slint::Window, _drag: crate::drag::Drag) -> bool {
    false
}

/// No progress on the launcher here: the desktops that show one each want
/// their own D-Bus interface. The end of a run still marks the window urgent.
pub fn show_progress(_window: &slint::Window, _shown: crate::progress::Indicator) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_executable_inside_the_appimage_counts() {
        let appimage = Path::new("/home/sam/Apps/HatchZip-x86_64.AppImage");
        let mount = Path::new("/tmp/.mount_HatchZabc123");
        let inside = Path::new("/tmp/.mount_HatchZabc123/usr/bin/hatchzip-gui");
        assert!(runs_from_appimage(
            Some(appimage),
            Some(mount),
            Some(inside)
        ));
        assert!(runs_from_appimage(Some(appimage), None, Some(appimage)));

        // A package install launched from another AppImage's launcher.
        let launcher = Path::new("/home/sam/Apps/Launcher.AppImage");
        let launcher_mount = Path::new("/tmp/.mount_Launchxyz");
        let installed = Path::new("/usr/bin/hatchzip-gui");
        assert!(!runs_from_appimage(
            Some(launcher),
            Some(launcher_mount),
            Some(installed)
        ));
        assert!(!runs_from_appimage(Some(launcher), None, Some(installed)));
        // A sibling folder that only shares the mount's name as a prefix.
        assert!(!runs_from_appimage(
            Some(launcher),
            Some(launcher_mount),
            Some(Path::new("/tmp/.mount_Launchxyz2/usr/bin/hatchzip-gui"))
        ));

        assert!(!runs_from_appimage(None, Some(mount), Some(inside)));
        assert!(!runs_from_appimage(Some(appimage), Some(mount), None));
    }

    #[test]
    fn only_an_absolute_xdg_config_home_counts() {
        let home = Some(PathBuf::from("/home/sam"));
        let fallback = Some(PathBuf::from("/home/sam/.config/hatchzip"));
        assert_eq!(
            config_dir_from(Some("/srv/conf".into()), home.clone()),
            Some(PathBuf::from("/srv/conf/hatchzip"))
        );
        assert_eq!(config_dir_from(Some("conf".into()), home.clone()), fallback);
        assert_eq!(
            config_dir_from(Some("./conf".into()), home.clone()),
            fallback
        );
        assert_eq!(config_dir_from(Some("".into()), home.clone()), fallback);
        assert_eq!(config_dir_from(None, home), fallback);
        assert_eq!(config_dir_from(Some("conf".into()), None), None);
        assert_eq!(
            config_dir_from(Some("/srv/conf".into()), None),
            Some(PathBuf::from("/srv/conf/hatchzip"))
        );
    }

    #[test]
    fn an_appimage_downloads_the_new_appimage() {
        assert_eq!(
            update_url_for(true, true),
            "https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x86_64.AppImage"
        );
    }

    #[test]
    fn an_appimage_on_arm_opens_the_release_page() {
        assert_eq!(
            update_url_for(true, false),
            "https://github.com/xevrion/hatchzip/releases/latest"
        );
    }

    #[test]
    fn a_package_install_opens_the_release_page() {
        assert_eq!(
            update_url_for(false, true),
            "https://github.com/xevrion/hatchzip/releases/latest"
        );
    }
}
