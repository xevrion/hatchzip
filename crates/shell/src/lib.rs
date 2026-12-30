//! Puts HatchZip in the file manager's right-click menu, per user, without
//! admin rights. Every archive entry runs the GUI with one of the command
//! line flags in [`ACTIONS`], which the GUI treats as already confirmed.
//! Folders get one entry, [`PACK`], which only opens the pack screen.
//!
//! Registration only ever writes entries under names HatchZip owns, and
//! [`unregister`] removes exactly those.

mod labels;
mod platform;

use std::path::{Path, PathBuf};

use anyhow::Result;

pub struct Action {
    /// Stable identifier, used in file and registry key names.
    pub id: &'static str,
    pub label: &'static str,
    /// The GUI's flags, put before the archive paths.
    pub flag: &'static str,
}

pub const ACTIONS: &[Action] = &[
    // First, where 7-Zip and WinRAR put theirs.
    Action {
        id: "extract-files",
        label: "Extract files…",
        flag: "--extract-files",
    },
    Action {
        id: "extract-here",
        label: "Extract here",
        flag: "--extract-here",
    },
    Action {
        id: "extract-here-keep",
        label: "Extract here (keep archive)",
        flag: "--keep-archive --extract-here",
    },
    Action {
        id: "extract-to",
        label: "Extract to a new folder",
        flag: "--extract-to",
    },
    Action {
        id: "test",
        label: "Test archive",
        flag: "--test",
    },
];

/// The one entry on folders. It opens the main window's pack screen with
/// the folder filled in, the same screen as File, Pack a folder: the folder
/// is kept unless the person ticks the box and types the confirmation, so
/// the entry itself never removes anything. A label of its own, since it
/// sits at the top level of the menu, not in a HatchZip submenu.
pub const PACK: Action = Action {
    id: "pack",
    label: "Pack with HatchZip",
    flag: "--pack",
};

/// File types the menu appears on. `.001` covers the first part of split
/// archives, which is the part HatchZip is opened with, and `.z01` the first
/// part of a native split ZIP. Windows sees only the
/// last extension of `game.tar.gz`, so `.gz`, `.xz` and `.zst` are listed;
/// one that holds no tar is refused before anything changes.
/// With RAR support, `.rar` and `.r00`, the second volume of an old-style
/// set; any volume opens the whole set.
#[cfg(not(feature = "rar"))]
pub const EXTENSIONS: &[&str] = &[
    "zip", "7z", "tar", "tgz", "gz", "tbz2", "tbz", "bz2", "txz", "xz", "zst", "tzst", "001", "z01",
];
#[cfg(feature = "rar")]
pub const EXTENSIONS: &[&str] = &[
    "zip", "7z", "tar", "tgz", "gz", "tbz2", "tbz", "bz2", "txz", "xz", "zst", "tzst", "001",
    "z01", "rar", "r00",
];

/// Every extension any build registers, so that unregistering from a build
/// without RAR support still removes what a build with it wrote.
pub const ALL_EXTENSIONS: &[&str] = &[
    "zip", "7z", "tar", "tgz", "gz", "tbz2", "tbz", "bz2", "txz", "xz", "zst", "tzst", "001",
    "z01", "rar", "r00",
];

/// Where the per-user menu entries live. [`Dirs::current`] is the real
/// location; tests point it somewhere temporary.
#[derive(Clone, Debug)]
pub struct Dirs {
    /// `$XDG_DATA_HOME` on Linux, `~/Library/Services` on macOS. Unused on
    /// Windows, where entries go to the per-user registry hive.
    pub data: PathBuf,
    /// `$XDG_CONFIG_HOME` on Linux, where Thunar keeps its actions. Unused
    /// elsewhere.
    pub config: PathBuf,
    /// `$XDG_CONFIG_DIRS` on Linux, where Thunar's default actions come
    /// from. Unused elsewhere.
    pub system_config: Vec<PathBuf>,
}

impl Dirs {
    pub fn current() -> Result<Self> {
        platform::current_dirs()
    }
}

/// Why [`register`] refused: the app runs from somewhere it won't stay, such
/// as a mounted disk image, so it has to be moved to Applications first.
#[derive(Debug)]
pub struct NotInstalled;

impl std::fmt::Display for NotInstalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "HatchZip runs from a disk image or a temporary copy; move it to Applications, \
             open it from there and try again",
        )
    }
}

impl std::error::Error for NotInstalled {}

/// Adds the menu entries, pointing them at `gui`, the `hatchzip-gui`
/// executable. Safe to run again, for instance after an update moves it.
/// Returns a short description of each place an entry was written.
pub fn register(dirs: &Dirs, gui: &Path) -> Result<Vec<String>> {
    platform::register(dirs, gui)
}

/// Removes every entry [`register`] could have written.
pub fn unregister(dirs: &Dirs) -> Result<Vec<String>> {
    platform::unregister(dirs)
}

/// Whether every entry this version writes is there, the folder entry
/// included.
pub fn is_registered(dirs: &Dirs) -> bool {
    platform::is_registered(dirs)
}

/// Whether an older version's entries are there without the ones added
/// since. Nothing re-registers on macOS and Linux when the app is updated,
/// so the app checks this when it starts and registers again.
pub fn is_outdated(dirs: &Dirs) -> bool {
    platform::has_archive_entries(dirs) && !platform::is_registered(dirs)
}
