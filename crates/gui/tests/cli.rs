//! The flags installers run. They must work with no display at all, since
//! an installer may run them before anyone logs in.

use std::process::Command;

/// The app with no display, and its config folders inside `home`, so a test
/// never reads or writes the real user's Thunar actions.
fn gui(home: &std::path::Path) -> Command {
    gui_at(env!("CARGO_BIN_EXE_hatchzip-gui").as_ref(), home)
}

fn gui_at(exe: &std::path::Path, home: &std::path::Path) -> Command {
    let mut cmd = Command::new(exe);
    // No display to open a window on, so any attempt would fail the run.
    cmd.env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY");
    cmd.env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CONFIG_DIRS", home.join("system-config"));
    cmd
}

#[test]
fn register_and_unregister_without_a_window() {
    // Elsewhere the entries go to the real registry; the Windows installer
    // test covers that.
    if std::env::consts::OS != "linux" {
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let menu = data.path().join("kio/servicemenus/hatchzip.desktop");

    let out = gui(data.path())
        .arg("--register-shell")
        .env("XDG_DATA_HOME", data.path())
        .env_remove("APPIMAGE")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let printed = String::from_utf8(out.stdout).unwrap();
    assert!(printed.contains("hatchzip.desktop"), "{printed}");
    let entry = std::fs::read_to_string(&menu).unwrap();
    assert!(
        entry.contains(env!("CARGO_BIN_EXE_hatchzip-gui")),
        "{entry}"
    );

    let out = gui(data.path())
        .arg("--unregister-shell")
        .env("XDG_DATA_HOME", data.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!menu.exists());
}

#[test]
fn an_appimage_registers_itself_not_its_mount() {
    if std::env::consts::OS != "linux" {
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(data.path()).unwrap();
    // The runtime mounts the image and runs the binary from inside it, with
    // the image's own path in $APPIMAGE and the mount in $APPDIR.
    let appimage = root.join("HatchZip-x86_64.AppImage");
    std::fs::write(&appimage, b"").unwrap();
    let mount = root.join(".mount_HatchZabc123");
    let inside = mount.join("usr/bin/hatchzip-gui");
    std::fs::create_dir_all(inside.parent().unwrap()).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_hatchzip-gui"), &inside).unwrap();

    let out = gui_at(&inside, &root)
        .arg("--register-shell")
        .env("XDG_DATA_HOME", &root)
        .env("APPIMAGE", &appimage)
        .env("APPDIR", &mount)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let entry = std::fs::read_to_string(root.join("kio/servicemenus/hatchzip.desktop")).unwrap();
    assert!(entry.contains(appimage.to_str().unwrap()), "{entry}");
    assert!(!entry.contains(mount.to_str().unwrap()), "{entry}");
}

#[test]
fn a_package_started_from_another_appimage_registers_itself() {
    if std::env::consts::OS != "linux" {
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(data.path()).unwrap();
    // A launcher that is itself an AppImage passes its variables on.
    let launcher = root.join("Launcher.AppImage");
    std::fs::write(&launcher, b"").unwrap();
    let launcher_mount = root.join(".mount_Launchxyz");
    std::fs::create_dir_all(&launcher_mount).unwrap();

    let out = gui(&root)
        .arg("--register-shell")
        .env("XDG_DATA_HOME", &root)
        .env("APPIMAGE", &launcher)
        .env("APPDIR", &launcher_mount)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let entry = std::fs::read_to_string(root.join("kio/servicemenus/hatchzip.desktop")).unwrap();
    assert!(
        entry.contains(env!("CARGO_BIN_EXE_hatchzip-gui")),
        "{entry}"
    );
    assert!(!entry.contains(launcher.to_str().unwrap()), "{entry}");
}
