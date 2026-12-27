use std::ffi::OsString;
use std::path::{Path, PathBuf};

mod drag_wayland;
mod drag_x11;

fn folder_to_show(path: &Path) -> &Path {
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    {
        path.parent().unwrap_or(path)
    } else {
        path
    }
}

pub(crate) fn open_folder(path: &Path) -> std::io::Result<()> {
    open::that_detached(folder_to_show(path))
}

pub(super) fn system_motion(apply: impl FnOnce(bool) + Send + 'static) {
    static REDUCED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if let Some(&value) = REDUCED.get() {
        apply(value);
        return;
    }
    std::thread::spawn(move || {
        // Never wait for another window's in-flight query on the UI thread.
        let value = *REDUCED.get_or_init(|| {
            async_io::block_on(futures_lite::future::or(portal_motion(), async {
                // Bound connection setup as well as the method call.
                async_io::Timer::after(std::time::Duration::from_millis(500)).await;
                None
            }))
            .unwrap_or(false)
        });
        let _ = slint::invoke_from_event_loop(move || apply(value));
    });
}

async fn portal_motion() -> Option<bool> {
    let bus = zbus::Connection::session().await.ok()?;
    let reply = bus
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.Settings"),
            "ReadOne",
            &("org.freedesktop.appearance", "reduced-motion"),
        )
        .await
        .ok()?;
    let value: zbus::zvariant::OwnedValue = reply.body().deserialize().ok()?;
    Some(u32::try_from(value).ok()? == 1)
}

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

/// Adwaita colors and spacing sit on top of the Fluent widgets.
pub const MAC_LOOK: bool = false;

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

/// Flatpak and Snap name the app they start in its environment, and both
/// update it on their own (GNOME Software and snapd by default). The names
/// are checked, not just set: a terminal in another snap or flatpak, such
/// as VS Code's, passes its own on to anything started from it. A deb, an
/// rpm, an AppImage or an AUR package can't be told from a copy put there
/// by hand, so those count as downloads.
pub fn update_channel() -> super::Channel {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    channel_for(&var("FLATPAK_ID"), &var("SNAP_NAME"))
}

fn channel_for(flatpak_id: &str, snap_name: &str) -> super::Channel {
    if flatpak_id == crate::APP_ID {
        super::Channel::Manager {
            name: "Flatpak",
            command: "flatpak update io.github.xevrion.hatchzip",
            updates_itself: true,
        }
    } else if snap_name == "hatchzip" {
        super::Channel::Manager {
            name: "Snap",
            command: "snap refresh hatchzip",
            updates_itself: true,
        }
    } else {
        super::Channel::Download
    }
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
/// Devanagari is named anyway: as a fallback it shares a line with the
/// default face, and parley 0.11 then measures its joined letters too narrow,
/// which cut the end off button labels. Without Noto installed the name is
/// skipped and fontconfig picks as before.
pub fn font_family(language: &str) -> &'static str {
    match language {
        "hi" => "Noto Sans Devanagari",
        // Keep fontconfig's preferred sans face on KDE and other desktops.
        _ if std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
            desktop
                .split(':')
                .any(|name| name.eq_ignore_ascii_case("gnome"))
        }) =>
        {
            super::installed_family(&["Adwaita Sans", "Cantarell"]).unwrap_or("")
        }
        _ => "",
    }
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

/// Rows dragged out go to the file manager as a `text/uri-list` of files:
/// over XDND on X11 and through the data device on Wayland, both started by
/// helpers of this app's own, since winit has no drag source.
pub const DRAG_OUT: bool = true;

/// The file manager is handed files that exist, so the entries are
/// extracted before the drop is complete, into a temporary folder; past
/// this much, "Extract selected…", which shows its progress, is the way.
pub const DRAG_LIMIT: Option<u64> = Some(1_000_000_000);

/// Where dragged entries go. A Flatpak's or a Snap's `/tmp` is its own,
/// which no file manager outside can read, so in one of those they go in
/// its cache folder under the home folder, which is the same path outside.
pub fn drag_temp_dir() -> PathBuf {
    drag_temp_dir_from(
        std::env::var_os("FLATPAK_ID").is_some(),
        std::env::var_os("XDG_CACHE_HOME"),
        std::env::var_os("SNAP_USER_COMMON"),
        std::env::temp_dir(),
    )
}

fn drag_temp_dir_from(
    flatpak: bool,
    cache: Option<OsString>,
    snap: Option<OsString>,
    temp: PathBuf,
) -> PathBuf {
    let absolute = |p: Option<OsString>| p.map(PathBuf::from).filter(|p| p.is_absolute());
    match (flatpak.then(|| absolute(cache)).flatten(), absolute(snap)) {
        (Some(cache), _) => cache,
        (None, Some(snap)) => snap,
        (None, None) => temp,
    }
}

/// On Wayland, starts following the presses on the window, whose serial
/// a drag needs; nothing to do on X11.
pub fn prepare_drag_out(window: &slint::winit_030::winit::window::Window) {
    use slint::winit_030::winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
    if let Ok(display) = window.display_handle()
        && let RawDisplayHandle::Wayland(wayland) = display.as_raw()
    {
        drag_wayland::prepare(wayland.display);
    }
}

struct Clipboard {
    uris: Vec<u8>,
    gnome: Vec<u8>,
}

impl Clipboard {
    fn new(files: &[PathBuf]) -> Self {
        let mut uris = Vec::new();
        let mut gnome = b"copy".to_vec();
        for path in files {
            let start = uris.len();
            append_uri(&mut uris, path);
            // GNOME wants the operation first, LF separators and no final LF.
            gnome.push(b'\n');
            gnome.extend_from_slice(&uris[start..]);
            uris.extend_from_slice(b"\r\n");
        }
        Self { uris, gnome }
    }
}

pub fn copy_files(window: &slint::Window, files: &[PathBuf]) -> anyhow::Result<()> {
    use anyhow::Context;
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};

    let data = Clipboard::new(files);
    window
        .with_winit_window(|w| match w.display_handle()?.as_raw() {
            RawDisplayHandle::Wayland(_) => drag_wayland::copy(data),
            RawDisplayHandle::Xlib(_) | RawDisplayHandle::Xcb(_) => drag_x11::copy(data),
            _ => anyhow::bail!("unsupported clipboard display"),
        })
        .context("finding the clipboard display")?
}

/// Starts dragging `drag` out of the window, from the press it is handling.
/// False when this display can't start one; the press is then given back.
pub fn drag_out(window: &slint::Window, drag: crate::drag::Drag) -> bool {
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::raw_window_handle::{
        HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
    };
    window
        .with_winit_window(|w| {
            let (Ok(handle), Ok(display)) = (w.window_handle(), w.display_handle()) else {
                return false;
            };
            match (handle.as_raw(), display.as_raw()) {
                (RawWindowHandle::Xlib(window), RawDisplayHandle::Xlib(display)) => {
                    display.display.is_some_and(|d| {
                        drag_on_x11(d, u32::try_from(window.window).unwrap_or(0), drag)
                    })
                }
                (RawWindowHandle::Wayland(window), RawDisplayHandle::Wayland(_)) => {
                    drag_wayland::start(window.surface, drag)
                }
                _ => false,
            }
        })
        .unwrap_or(false)
}

/// Takes the pointer from winit's connection for one of this drag's own,
/// then follows it on a thread, which extracts the entries when they are
/// dropped on a window that takes them.
fn drag_on_x11(
    display: std::ptr::NonNull<std::ffi::c_void>,
    window: u32,
    drag: crate::drag::Drag,
) -> bool {
    let Ok(session) = drag_x11::Session::new(window) else {
        return false;
    };
    let Ok(xlib) = x11_dl::xlib::Xlib::open() else {
        return false;
    };
    // SAFETY: winit's Display, open while its window is, used on the thread
    // winit uses it on, between two of its events. The press gave winit
    // the pointer; this hands it back so the drag's connection can take it.
    unsafe {
        (xlib.XUngrabPointer)(display.as_ptr().cast(), 0);
        (xlib.XFlush)(display.as_ptr().cast());
    }
    if session.grab().is_err() {
        return false;
    }
    std::thread::spawn(move || {
        let result = (|| {
            let work = crate::drag::new_work()?;
            let list = uri_list(drag.paths(&work));
            let ended = session.run(|| {
                crate::drag::extract_all(&drag, &work)?;
                Ok(list)
            });
            // Nothing took the files, so nothing reads the folder.
            if !matches!(ended, Ok(drag_x11::Ended::Dropped)) {
                let _ = std::fs::remove_dir_all(&work);
            }
            ended
        })();
        if let Err(e) = result {
            crate::main_window::drag_failed(e);
        }
        crate::main_window::drag_ended();
    });
    true
}

/// A `text/uri-list` of `paths` (RFC 2483), each a `file://` URI with every
/// byte but the unreserved ones and `/` percent-encoded (RFC 8089), so any
/// name, in any encoding, reads back as the same bytes.
fn uri_list(paths: impl IntoIterator<Item = PathBuf>) -> Vec<u8> {
    let mut list = Vec::new();
    for path in paths {
        append_uri(&mut list, &path);
        list.extend_from_slice(b"\r\n");
    }
    list
}

fn append_uri(list: &mut Vec<u8>, path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let absolute = std::path::absolute(path);
    let path = absolute.as_deref().unwrap_or(path);
    list.extend_from_slice(b"file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            list.push(b);
        } else {
            list.extend_from_slice(format!("%{b:02X}").as_bytes());
        }
    }
}

/// No progress on the launcher here: the desktops that show one each want
/// their own D-Bus interface. The end of a run still marks the window urgent.
pub fn show_progress(_window: &slint::Window, _shown: crate::progress::Indicator) {}

/// Only Windows opens a console window for a program the app starts.
pub fn hide_console(_command: &mut std::process::Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_bundle_shows_its_parent() {
        let dir = Path::new("/tmp/out");
        assert_eq!(folder_to_show(&dir.join("Tool.app")), dir);
        assert_eq!(folder_to_show(dir), dir);
    }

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
    fn clipboard_names_the_same_files_for_gnome_and_uri_list() {
        let data = Clipboard::new(&["/tmp/a #1".into(), "/tmp/ä\n%".into()]);
        assert_eq!(
            data.uris,
            b"file:///tmp/a%20%231\r\nfile:///tmp/%C3%A4%0A%25\r\n"
        );
        assert_eq!(
            data.gnome,
            b"copy\nfile:///tmp/a%20%231\nfile:///tmp/%C3%A4%0A%25"
        );
    }

    #[test]
    fn a_uri_list_names_each_file_with_every_odd_byte_encoded() {
        use std::os::unix::ffi::OsStrExt;
        let odd = std::ffi::OsStr::from_bytes(b"/tmp/x/caf\xe9 #1%.txt");
        let list = uri_list([
            PathBuf::from("/tmp/hatchzip-drag-7/0/out/game/readme.txt"),
            PathBuf::from("/tmp/hatchzip-drag-7/0/out/Über ünd 日本"),
            PathBuf::from(odd),
        ]);
        assert_eq!(
            String::from_utf8(list).unwrap(),
            "file:///tmp/hatchzip-drag-7/0/out/game/readme.txt\r\n\
             file:///tmp/hatchzip-drag-7/0/out/%C3%9Cber%20%C3%BCnd%20%E6%97%A5%E6%9C%AC\r\n\
             file:///tmp/x/caf%E9%20%231%25.txt\r\n"
        );
        assert!(uri_list(Vec::<PathBuf>::new()).is_empty());
    }

    #[test]
    fn a_sandbox_keeps_dragged_files_where_the_file_manager_can_read_them() {
        let temp = PathBuf::from("/tmp");
        let cache = Some(OsString::from(
            "/home/sam/.var/app/io.github.xevrion.hatchzip/cache",
        ));
        let snap = Some(OsString::from("/home/sam/snap/hatchzip/common"));
        assert_eq!(drag_temp_dir_from(false, None, None, temp.clone()), temp);
        // Outside a Flatpak the cache folder is no reason to leave /tmp.
        assert_eq!(
            drag_temp_dir_from(false, cache.clone(), None, temp.clone()),
            temp
        );
        assert_eq!(
            drag_temp_dir_from(true, cache.clone(), None, temp.clone()),
            PathBuf::from("/home/sam/.var/app/io.github.xevrion.hatchzip/cache")
        );
        assert_eq!(
            drag_temp_dir_from(false, None, snap.clone(), temp.clone()),
            PathBuf::from("/home/sam/snap/hatchzip/common")
        );
        // A relative folder is no place to name in a URI.
        assert_eq!(
            drag_temp_dir_from(true, Some("cache".into()), None, temp.clone()),
            temp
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
    fn flatpak_and_snap_update_themselves() {
        assert_eq!(channel_for("", ""), super::super::Channel::Download);
        // Inherited from another app's sandbox, as in VS Code's terminal.
        assert_eq!(
            channel_for("com.visualstudio.code", "code"),
            super::super::Channel::Download
        );
        for (flatpak, snap, command) in [
            (
                "io.github.xevrion.hatchzip",
                "",
                "flatpak update io.github.xevrion.hatchzip",
            ),
            ("", "hatchzip", "snap refresh hatchzip"),
        ] {
            let channel = channel_for(flatpak, snap);
            assert!(channel.updates_itself());
            assert!(
                matches!(channel, super::super::Channel::Manager { command: c, .. } if c == command)
            );
        }
    }

    #[test]
    fn a_package_install_opens_the_release_page() {
        assert_eq!(
            update_url_for(false, true),
            "https://github.com/xevrion/hatchzip/releases/latest"
        );
    }
}
