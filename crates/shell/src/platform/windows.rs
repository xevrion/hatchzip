//! Explorer's classic context menu, through per-user registry keys under
//! `HKCU\Software\Classes\SystemFileAssociations`. They add a HatchZip
//! submenu to each archive type without taking over its file association.
//! Windows 11 shows the classic menu under "Show more options"; a top-level
//! entry there needs a packaged shell extension. Folders get one entry,
//! under `Directory` for a selected folder and `Directory\Background` for
//! the folder the window shows.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

use crate::{ACTIONS, ALL_EXTENSIONS, Dirs, EXTENSIONS, PACK};

const BASE: &str = r"Software\Classes\SystemFileAssociations";

fn menu_key(ext: &str) -> String {
    format!(r"{BASE}\.{ext}\shell\HatchZip")
}

/// The folder verbs and what each passes: `%1` is the selected folder, `%V`
/// the open one when the click lands on the window's background.
const FOLDER_KEYS: &[(&str, &str)] = &[
    (r"Software\Classes\Directory\shell\HatchZipPack", "%1"),
    (
        r"Software\Classes\Directory\Background\shell\HatchZipPack",
        "%V",
    ),
];

pub fn current_dirs() -> Result<Dirs> {
    Ok(Dirs {
        data: std::env::temp_dir(),
        config: PathBuf::new(),
        system_config: Vec::new(),
    })
}

pub fn register(_dirs: &Dirs, gui: &Path) -> Result<Vec<String>> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let exe = gui.to_string_lossy();
    let mut written = Vec::new();
    for ext in EXTENSIONS {
        let path = menu_key(ext);
        // Items are numbered in their key names, so an older registration
        // whose numbers have shifted would leave duplicates behind.
        let _ = hkcu.delete_subkey_all(&path);
        let (menu, _) = hkcu
            .create_subkey(&path)
            .with_context(|| format!("creating HKCU\\{path}"))?;
        menu.set_value("MUIVerb", &"HatchZip")?;
        menu.set_value("Icon", &format!("\"{exe}\",0"))?;
        // An empty SubCommands value turns the entry into a submenu built
        // from its own `shell` key.
        menu.set_value("SubCommands", &"")?;
        for (i, a) in ACTIONS.iter().enumerate() {
            // Explorer orders submenu items by key name.
            let (item, _) = menu.create_subkey(format!(r"shell\{:02}{}", i + 1, a.id))?;
            item.set_value("MUIVerb", &a.label)?;
            let (command, _) = item.create_subkey("command")?;
            command.set_value("", &format!("\"{exe}\" {} \"%1\"", a.flag))?;
        }
        written.push(format!("Explorer: .{ext} files"));
    }
    for (path, arg) in FOLDER_KEYS {
        let (verb, _) = hkcu
            .create_subkey(path)
            .with_context(|| format!("creating HKCU\\{path}"))?;
        verb.set_value("MUIVerb", &PACK.label)?;
        verb.set_value("Icon", &format!("\"{exe}\",0"))?;
        let (command, _) = verb.create_subkey("command")?;
        command.set_value("", &format!("\"{exe}\" {} \"{arg}\"", PACK.flag))?;
    }
    written.push("Explorer: folders".to_owned());
    Ok(written)
}

pub fn unregister(_dirs: &Dirs) -> Result<Vec<String>> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let paths = ALL_EXTENSIONS
        .iter()
        .map(|ext| menu_key(ext))
        .chain(FOLDER_KEYS.iter().map(|(path, _)| path.to_string()));
    for path in paths {
        match hkcu.delete_subkey_all(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("removing HKCU\\{path}"));
            }
            _ => {}
        }
    }
    Ok(Vec::new())
}

pub fn is_registered(dirs: &Dirs) -> bool {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    has_archive_entries(dirs) && FOLDER_KEYS.iter().all(|(k, _)| hkcu.open_subkey(k).is_ok())
}

pub fn has_archive_entries(_dirs: &Dirs) -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(menu_key(EXTENSIONS[0]))
        .is_ok()
}
