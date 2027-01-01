//! Explorer's classic context menu, through per-user registry keys under
//! `HKCU\Software\Classes\SystemFileAssociations`. They add a HatchZip
//! submenu to each archive type without taking over its file association.
//! Windows 11 shows the classic menu under "Show more options"; the packaged DLL
//! uses the same actions in the main menu. Folders get one entry,
//! under `Directory` for a selected folder and `Directory\Background` for
//! the folder the window shows.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;
use winreg::types::ToRegValue;

use crate::{ACTIONS, ALL_EXTENSIONS, Action, Dirs, EXTENSIONS, PACK};

impl Action {
    pub fn explorer_label(&self) -> &'static str {
        self.localized_label(&sys_locale::get_locale().unwrap_or_default())
    }
}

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
        let menu = create(&hkcu, &path)?;
        set(&menu, &path, "MUIVerb", &"HatchZip")?;
        set(&menu, &path, "Icon", &format!("\"{exe}\",0"))?;
        // An empty SubCommands value turns the entry into a submenu built
        // from its own `shell` key.
        set(&menu, &path, "SubCommands", &"")?;
        for (i, a) in ACTIONS.iter().enumerate() {
            // Explorer orders submenu items by key name.
            let item_path = format!(r"{path}\shell\{:02}{}", i + 1, a.id);
            let item = create(&hkcu, &item_path)?;
            set(&item, &item_path, "MUIVerb", &a.explorer_label())?;
            let command_path = format!(r"{item_path}\command");
            let command = create(&hkcu, &command_path)?;
            set(
                &command,
                &command_path,
                "",
                &format!("\"{exe}\" {} \"%1\"", a.flag),
            )?;
        }
        written.push(format!("Explorer: .{ext} files"));
    }
    for (path, arg) in FOLDER_KEYS {
        let verb = create(&hkcu, path)?;
        set(&verb, path, "MUIVerb", &PACK.explorer_label())?;
        set(&verb, path, "Icon", &format!("\"{exe}\",0"))?;
        let command_path = format!(r"{path}\command");
        let command = create(&hkcu, &command_path)?;
        set(
            &command,
            &command_path,
            "",
            &format!("\"{exe}\" {} \"{arg}\"", PACK.flag),
        )?;
    }
    written.push("Explorer: folders".to_owned());
    if let Err(e) = package(gui, true) {
        written.push(format!("Windows 11 menu: skipped, {e:#}"));
    }
    Ok(written)
}

/// Creates `HKCU\<path>`. A bare `?` would show only "Access is denied.
/// (os error 5)", with nothing to say which key a policy or another tool
/// locked.
fn create(hkcu: &RegKey, path: &str) -> Result<RegKey> {
    hkcu.create_subkey(path)
        .map(|(key, _)| key)
        .with_context(|| format!("creating HKCU\\{path}"))
}

/// Writes the value `name` of `key`, which lives at `HKCU\<path>`.
fn set<T: ToRegValue>(key: &RegKey, path: &str, name: &str, value: &T) -> Result<()> {
    key.set_value(name, value).with_context(|| {
        let name = if name.is_empty() { "(Default)" } else { name };
        format!("writing {name} in HKCU\\{path}")
    })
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
    let gui = std::env::current_exe().context("finding the installed HatchZip app")?;
    package(&gui, false)?;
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

// Both installers (including MSI rollback) and Settings use this same pair
// of operations. Portable and unsigned builds have no identity package.
// Keep paths out of the PowerShell source, even for a custom install folder.
fn package(gui: &Path, install: bool) -> Result<()> {
    use std::os::windows::process::CommandExt;

    let msix = gui.with_file_name("HatchZip.Menu.msix");
    // Uninstall must also repair a registration whose source file was lost.
    if install && !msix.is_file() {
        return Ok(());
    }
    let system = std::env::var_os("SystemRoot").context("finding Windows")?;
    let powershell = PathBuf::from(system).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let script = if install {
        r"$ErrorActionPreference='Stop'
          if ([Environment]::OSVersion.Version.Build -ge 22000) {
              Add-AppxPackage -Path $env:HZ_MENU -ExternalLocation (Split-Path -LiteralPath $env:HZ_MENU)
          }"
    } else {
        r"$ErrorActionPreference='Stop'
          Get-AppxPackage -Name Xevrion.HatchZip.Menu | Remove-AppxPackage"
    };
    let output = std::process::Command::new(powershell)
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("HZ_MENU", &msix)
        .output()
        .context("running Windows PowerShell for the Explorer menu")?;
    anyhow::ensure!(
        output.status.success(),
        "Windows could not update the Explorer menu. Check the package signature and try again. {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
