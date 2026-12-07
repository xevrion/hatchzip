use std::path::PathBuf;

/// The settings switch, named after this system's file manager.
pub const SHELL_MENU_NAME: super::ShellMenuName = super::ShellMenuName::Files;

/// The file managers hatchzip-shell knows (Dolphin, GNOME Files, Nemo, Thunar).
pub const SHELL_MENU: bool = true;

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
    let appimage = std::env::var_os("APPIMAGE").is_some_and(|v| !v.is_empty());
    update_url_for(appimage, cfg!(target_arch = "x86_64"))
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

/// `$XDG_CONFIG_HOME/hatchzip`, or `~/.config/hatchzip`.
pub fn config_dir() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => std::env::home_dir()?.join(".config"),
    };
    Some(base.join("hatchzip"))
}

/// File managers pass the files as arguments here, so there is nothing to
/// listen for.
pub fn forward_opened_files(_on_open: impl Fn(PathBuf) + 'static) {}

/// winit has no way to start a drag from the window here, on X11 or
/// Wayland, so rows can't be dragged out; "Extract selected…" does it.
pub const DRAG_OUT: bool = false;

/// Nothing is dragged, so there is nothing to limit.
pub const DRAG_LIMIT: Option<u64> = None;

/// Never called while [`DRAG_OUT`] is false; starts nothing.
pub fn drag_out(_window: &slint::Window, _drag: crate::drag::Drag) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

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
