# hatchzip-gui

The HatchZip desktop app, built with [Slint](https://slint.dev) under its Royalty-free 2.0 license. It drives the same engine as the `hatchzip` command, through `hatchzip-core`'s `session`, `engine` and `restore` modules.

```sh
cargo run -p hatchzip-gui                         # main window
cargo run -p hatchzip-gui -- game.zip             # main window with an archive open
cargo run -p hatchzip-gui -- --extract-here game.zip
cargo run -p hatchzip-gui -- --keep-archive --extract-here game.zip
cargo run -p hatchzip-gui -- --extract-to game.zip
cargo run -p hatchzip-gui -- --test game.zip
cargo run -p hatchzip-gui -- --extract-here a.zip b.7z c.tar.gz   # one after another
cargo run -p hatchzip-gui -- --register-shell     # add the right-click menu, print where, exit
cargo run -p hatchzip-gui -- --unregister-shell   # remove it, exit
```

The task forms are what file manager menus call, and installers run the two shell flags, so none of them change. `--keep-archive` goes with `--extract-here` or `--extract-to`. Each task form takes several archives, which one window works through in turn: each is checked just before it starts, and one that fails or doesn't fit makes way for the next, with the archives that did not complete named at the end. A pause holds the rest until it is resumed; "Restore archive" drops the rest. Dolphin, GNOME Files, Nemo, Caja, PCManFM-Qt and Finder's Quick Actions hand over the whole selection. Explorer starts the command once per selected file, so the first process to lock `queue/<entry>.lock` (in `%LOCALAPPDATA%\HatchZip` on Windows, next to the settings elsewhere) owns the queue: it waits until no other archive has arrived for 300 ms, and every other process writes its archives to a job file there and exits once the owner has taken it. Archives the same entry sends while the queue runs join it, on every system, except "Extract files", whose later right-clicks ask for their own folder in their own window; a right-click after the queue ends or pauses gets a window of its own. An archive already queued or running is not added again, but one that failed can be asked for again. A job file that nobody takes within 10 seconds is taken back and opens its own window, unless it can't be removed, and one older than a minute is removed without running. Selecting every volume of a split set queues the set once. The shell flags open no window. Inside an AppImage they register `$APPIMAGE`, not the temporary mount the app runs from.

## Behavior

| | |
|---|---|
| Passwords | Asked in the window when an archive needs one, and again after a wrong one. Kept in memory for this process only; a run continued later asks again. |
| RAR volumes in separate folders | Open the first volume to pick missing volumes from other folders or drives. For following volumes, HatchZip also checks the last folder you picked from. When in-place extraction is available, the space plan counts only space freed on the destination drive. Clear "Remove the archive during extraction" to keep every volume. To resume, reopen the first volume. Reconnect disconnected drives or pick the new locations of volumes still needed. |
| Existing files | When files the archive would write already exist in the destination, the main window and the task window ask once, with the number of files, whether to replace them, before anything is touched. "Replace" extracts as `hatchzip extract --replace` does; "Cancel" stops with nothing modified. Settings, "When a file already exists" can answer for every file instead: Replace as `--replace`, Skip as `--skip-existing`. A resumed run follows its journal and does not ask again. |
| Updates | Help > "Check for updates" opens the download for the install it is running: the setup, the MSI or the portable zip on Windows, the dmg for this Mac's architecture on macOS, and the AppImage when it was started from one. Anywhere else it opens the latest release page. The app makes no network connections itself. |
| Giving up | A paused or partially extracted archive offers "Restore archive", which runs `hatchzip_core::restore` on a worker thread. Not for an extraction that keeps its archive, which was never changed. |
| Dragging out | Rows of the contents tree dragged into Explorer or the Finder are extracted there, with the archive kept, through the engine as for "Extract selected…" (`src/drag.rs`). A drag starts once a press moves 5 px; a selected row takes the selection, another row goes alone, and the dragged rows are dimmed until the drop. Only for an archive nothing was extracted from, while nothing runs; a run that changes the archive waits for a drop still being written. Windows (`platform/windows.rs`): OLE `DoDragDrop` with a CF_HDROP of paths under `%TEMP%\hatchzip-drag-<pid>`, extracted when the button is released over a folder that accepts the files, before Explorer copies them; the window waits for that, so a drag is limited to 1 GB, and the folder is removed when the app closes (or a day later, after a crash). macOS (`platform/macos.rs`): one `NSFilePromiseProvider` per row; the Finder asks for each once it knows the folder, and it is extracted next to it, on a thread of its own, and moved into place. Linux: winit has no drag source, so the gesture does nothing. |
| Keeping the archive | "Remove the archive during extraction", on by default. Cleared, the space plan is for every file, in bold next to what removing the archive would need, and the panel says when only removing it fits. A half-extracted archive continues the way it started. |
| Packing a folder | File > "Pack a folder…", the start screen's "Pack a folder…" button, or a folder dropped on the window opens the Pack screen (`ui/pack.slint`, `src/pack.rs`): the folder's size, where the ZIP goes (`<folder>.zip` next to it, "Browse…" to change it) and the disk space both ways, worked out by `hatchzip_core::pack::plan` and `pack::remove::plan` before anything is written. The folder is kept by default, as `hatchzip pack --keep-source` does; the button is disabled when the worst-case archive and the reserve do not fit. "Remove files from the folder as they are packed" runs `pack::remove::run`, as `--remove-sources` does, which removes each file only after its bytes are in the archive, flushed, compared and journaled. It starts only after the folder's name is typed into the "This is not a backup" prompt; Cancel or a wrong name changes nothing. A pack that keeps the folder is cancelled with nothing left behind; one that removes files pauses between batches. Opening the folder again after a pause, a failure or a crash shows "Continue packing" and "Put the files back" (`pack::remove::restore`), and continuing asks nothing more. A run, Continue packing and Put the files back each check that the folder's path still names the folder the screen planned (`pack::remove::FolderId`, kept in the pack's journal too) and that the journal is still there; otherwise they start nothing and plan the folder again. A restore that stopped opens on "Finish putting the files back". Deflate at level 6, the command line's default; there is no compression setting yet. |
| Damaged entries | A run that stops at an entry whose data does not decode fails as before, and the failed state (main and task window) explains `--skip-damaged` and offers "Continue past damaged entries". With the archive removed as it is extracted the offer asks once more ("Remove their data and continue"), since the entry's archive bytes are released like any other's; a kept archive loses nothing, so it does not ask. The next run goes past damage as `hatchzip extract --skip-damaged` does: what decodes is saved as `NAME.damaged`, and the finished state lists every damaged entry in the window's language, with where `hatchzip-damaged-entries.txt` was left. It is a choice for that window's run, never a saved setting. An extraction a command line run already allowed to go past damage is finished here the same way. "Restore archive" is still refused for one. |
| Settings | A window of its own (`ui/settings-window.slint`, wired in `main_window.rs`), opened from File > Settings… or the gear, one instance. Sections: General (language, appearance, after extracting, closing the progress window), Extraction (removing the archive, verifying first, reserved space, default destination, existing files), Integration (the right-click menu, where `platform::SHELL_MENU`), Advanced (the file's path, Reset). Every change applies and is saved at once, and the main window's reserve, verify and remove controls follow it both ways. Saved to `~/.config/hatchzip/settings.json`, `%APPDATA%\HatchZip\settings.json` or `~/Library/Application Support/HatchZip/settings.json`. A missing or broken file means the defaults; a value this version can't read means the default for that one setting. The right-click menu switch is hidden on macOS, where hatchzip-shell can't add Finder entries yet. |
| Identity | App id and X11 class `io.github.xevrion.hatchzip`, matching the desktop file. On Windows `build.rs` embeds `assets/icon/hatchzip.ico` and the version into the exe. |

## Drawing

| | |
|---|---|
| Style | Picked at build time in `build.rs`: Fluent on Windows and Linux, Cupertino on macOS. `SLINT_STYLE` overrides it. |
| Renderer | FemtoVG (OpenGL) first on Linux and macOS; software renderer on Windows. `SLINT_BACKEND=winit-femtovg` uses OpenGL on Windows; `SLINT_BACKEND=winit-software` forces the software renderer anywhere. |
| Theme | Light or dark, following the system. |

Files dropped on the window open on Windows, macOS and X11, and files the Finder opens or hands to the app on macOS arrive as Apple Events, which `platform/macos.rs` answers. winit 0.30 doesn't report drops on Wayland.

## Tests

`cargo test -p hatchzip-gui` runs the unit tests, `tests/cli.rs` for the shell flags, and `tests/ui.rs`, which drives the real windows headlessly through Slint's testing backend. `tests/ui_space.rs` does the same on a disk faked to have room for extracting in place but not for keeping the archive. Set `HATCHZIP_GUI_SHOTS=<dir>` to also save every state they pass through as a PNG, in light and dark.

## Screenshots

`examples/screenshots.rs` opens every window through the real window system and saves each state as a PNG: the main window (start, an open archive with its contents and the disk space plan, a plan that does not fit, running, done, failed), every Settings section and the Reset prompt, About, and the right-click window running and done. Each is drawn in light and dark and in every bundled language, at the default size, and the main and Settings windows also at their minimum size, as `<scene>-<language>-<theme>[-min].png`.

```sh
SLINT_BACKEND=winit-software cargo run --example screenshots -p hatchzip-gui -- shots
```

The `screenshots` workflow runs it on Linux (under Xvfb), macOS and Windows for every pull request that changes `crates/gui`, and on demand from the Actions tab. The images are in the run's `screenshots-<os>` artifacts, kept for 14 days. It is not a required check.
