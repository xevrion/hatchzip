<p align="center"><img src="assets/icon/png/hatchzip-256.png" width="128" height="128" alt="HatchZip icon"></p>

<h1 align="center">HatchZip</h1>

<p align="center">
  Extract huge archives in place. The archive shrinks as your files hatch,<br>
  so you only need free space for the output, not for the output <em>and</em> the archive.
</p>

<h4 align="center">
  <a href="https://hatchzip.dev">hatchzip.dev</a> |
  <a href="#installation">Installation</a> |
  <a href="#usage">Usage</a> |
  <a href="#is-hatchzip-safe">Safety</a> |
  <a href="docs/how-it-works.md">How it works</a> |
  <a href="CONTRIBUTING.md">Contributing</a>
</h4>

<p align="center">
  <a href="https://trendshift.io/repositories/316745"><img src="https://trendshift.io/api/badge/trendshift/repositories/316745/daily" alt="#10 Repository Of The Day on Trendshift" width="250" height="55" /></a>
  <a href="https://trendshift.io/repositories/316745"><img src="https://trendshift.io/api/badge/trendshift/repositories/316745/daily?language=Rust" alt="#2 Rust Repository Of The Day on Trendshift" width="250" height="55" /></a>
</p>

<p align="center">
  <a href="https://github.com/xevrion/hatchzip/actions/workflows/ci.yml"><img src="https://github.com/xevrion/hatchzip/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://scorecard.dev/viewer/?uri=github.com/xevrion/hatchzip"><img src="https://api.scorecard.dev/projects/github.com/xevrion/hatchzip/badge" alt="OpenSSF Scorecard" /></a>
  <a href="#license"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="MIT or Apache-2.0 licensed" /></a>
  <img src="https://img.shields.io/badge/platform-linux%20%7C%20windows%20%7C%20macos-blue.svg" alt="Linux, Windows and macOS" />
</p>

<p align="center">
  <img src="docs/media/hatchzip.gif" width="720" alt="HatchZip extracts the last part of the archive, then cuts it off the archive file, so the disk never holds the archive and all the files at once" />
</p>

HatchZip is a free, open-source archive extractor for Windows, macOS and Linux, with a desktop app and a command line tool. It extracts ZIP, 7z, RAR, tar and split archives in place, for when there is not enough disk space to extract an archive next to itself, such as a large game download on a nearly full disk. Download it from [hatchzip.dev](https://hatchzip.dev).

A 180 GB game download that unpacks to 200 GB needs 380 GB of disk with WinRAR, 7-Zip or `unzip`, because the archive and everything extracted from it have to exist at the same time. HatchZip needs a little over 200 GB. It extracts the archive from the end and cuts each finished part off the archive file as it goes, so the space the archive gives back is reused for the next files.

It checks that the extraction will fit before it changes anything, keeps a safety margin of free space the whole way through, and can be stopped or crash at any moment and pick up where it left off. It reads ZIP, 7z, tar, `.tar.gz`, `.tar.bz2`, `.tar.xz`, `.tar.zst`, single `.xz`, `.zst`, `.gz` and `.bz2` files such as disk images and dumps, RAR volume sets, split archives, ar archives and `.deb` packages, and ISO 9660 and UDF disc images. `.rpm` packages and `.dmg` disk images are extracted too, with the archive kept.

### Get it

> [!IMPORTANT]
> HatchZip is only distributed from this repository's [releases](https://github.com/xevrion/hatchzip/releases) and its site, [hatchzip.dev](https://hatchzip.dev). Other sites using the name, such as hatchzip.com, are not affiliated with this project.

No coding needed. **[Download for Windows](https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x64-setup.exe)** (Windows 10 and 11), or for [macOS (Apple Silicon)](https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-aarch64.dmg), [macOS (Intel)](https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x86_64.dmg) and [Linux](#installation).

1. Run the installer. Windows may show "Windows protected your PC" because the Windows downloads are not code-signed yet: choose **More info**, then **Run anyway**. On a Mac the app is signed and notarized, so at most macOS asks once whether to open an app downloaded from the internet.
2. Right-click the archive, choose **HatchZip**, then **Extract here**. On Windows 11, the Microsoft Store app and installers with the signed Explorer extension put HatchZip on the first menu. If it is missing, choose **Show more options**. On macOS the entries are under **Quick Actions**, once the menu is [turned on](#right-click-menu-on-macos) and the HatchZip actions are ticked once under **Quick Actions**, **Customize…** (macOS adds them turned off). To pick the destination folder first, choose **Extract files…** instead.
3. Or open HatchZip from the Start menu, open the archive, and choose **Extract**.

HatchZip is free. If it saves you space, you can [support it](https://hatchzip.dev/sponsor.html) ([中文](https://hatchzip.dev/zh-sponsor.html)).

HatchZip shows whether the files will fit before it changes anything. The archive is used up as the files come out, so when it finishes, only the extracted files are left.

The app's start screen lists the three most recent extractions with the space each gave back. **Open folder** shows the output; for a run that stopped, **Continue** opens the archive again, once it is checked to be the same file, so the extraction can be resumed.

**Extract here** puts an archive with one folder or one file at its top next to the archive. An archive with several files or folders at its top goes into a new folder named after it, so its files never mix with what is already there. The progress window closes when the extraction completes; to keep it open, clear **Close the progress window when extraction completes** in the app's [settings](#settings).

With several archives selected, one progress window extracts them one after another, checking the space for each just before it starts, so they never compete for the disk. An archive that fails or does not fit makes way for the next, and the window names the archives that did not complete once the others are done.

The contents list shows folders first and sorts names in natural order, so `part2` comes before `part10`.

To take only some files or folders out, select them in the app's contents list (Ctrl+click or Cmd+click adds a row, Shift+click a range, Space the row under the cursor), then choose **Extract selected…** and the destination folder. Only those are extracted, and the archive is always kept.

The **Filter by name** box above the contents list (Ctrl+F, or Cmd+F on macOS) shows only the rows whose name or path contains what you type, with the folders that hold them; Escape clears it. While the box has text, the main button reads **Extract selected…** and extracts the chosen rows that are shown, or every shown row if none is chosen, into a folder you pick, keeping the archive. Chosen rows the filter hides are left out until it is cleared.

Double-click a supported document, image, audio or video file in the contents list to open a read-only temporary copy in the system's default app. **Enter** or **Open from archive…** does the same for the row under the cursor. HatchZip extracts only that file and never writes changes back to the archive. This does not restrict what the default app can do. HatchZip reuses the temporary copy when you reopen the same entry. When you open another archive or start an extraction, it keeps the three newest copies, since a viewer may still have them open, and tries to remove the older ones; while the kept copies add up to more than 2 GiB, older ones go too, but the newest always stays. It tries to remove the rest when it quits, and again at startup for copies more than a day old. Use **Extract selected…** to keep a permanent copy.

To copy files or folders from the contents list, select them and press **Ctrl+C** (**Cmd+C** on macOS), or right-click a row and choose **Copy**. Wait for HatchZip to finish preparing the files, then paste them into Explorer, Finder or a Linux file manager. The archive stays unchanged. HatchZip removes the temporary files when it copies another selection or closes.

Rows can also be dragged from the contents list into a folder in Explorer, the Finder or a Linux file manager (Linux from 0.2.1, on X11 and Wayland). Dragging a selected row takes the whole selection; any other row goes alone. The archive is kept, as with **Extract selected…**. On Windows and Linux the entries are extracted when they are dropped, into a temporary folder that the file manager copies from and that is removed when HatchZip closes; up to 1 GB can be dragged at once. On macOS the Finder has each entry written straight into the folder it was dropped in.

While a run works, the taskbar button on Windows shows its progress, and the Dock icon on macOS shows its percentage. On Windows a run that fails while the window is in the background turns the taskbar button red until you switch to the window or start another run. When a run ends while the window is in the background, the app asks for attention once (a Dock bounce, a taskbar flash, or the window manager's urgency hint on Linux).

To keep the archive when there is room for both, choose **Extract here (keep archive)** in the right-click menu. To always keep archives, as other extractors do, clear **Remove the archive during extraction** in the app's [settings](#settings); every right-click entry then keeps the archive too. That is a normal extraction: the archive is not changed, and space is required for all extracted files.

### Settings

Open them with **File > Settings…** (Ctrl+, or Cmd+, on macOS), or the gear at the top right of the window. Every change applies at once and is saved; the main window's own controls and the right-click menu's windows use the same settings.

The app is in English, Arabic, Spanish, Hindi, Indonesian, Korean, Russian, Simplified Chinese, Swedish and Turkish. It follows the system language until another is chosen under **Language**. In Arabic the windows are laid out right to left.

| Section | Setting | Default |
|---|---|---|
| General | **Language**: the system's, or English, Arabic, Spanish, Hindi, Indonesian, Korean, Russian, Simplified Chinese, Swedish or Turkish | The system language |
| General | **Appearance**: System, Light or Dark | System |
| General | **Reduce motion**: no animated transitions. The system's own setting on macOS, Windows and GNOME does the same | Off |
| General | **After extracting**: do nothing, or open the destination folder | Do nothing |
| General | **Remember recent extractions on this device**, listed on the start screen. Turning it off or **Clear history** forgets the list; extracted files and progress files stay | On |
| General | **Close the progress window when extraction completes**, for the window the right-click menu opens | On |
| General | **Show what's new after an update** | On |
| General | **Check for updates automatically**, only in the setup, the MSI, the portable zip, the dmg and the AppImage; see [Updating](#updating) | Asked once; off unless you say yes |
| General | **Remind me when this version is old**, not shown while updates are checked automatically or where the install updates itself | On |
| Extraction | **Remove the archive during extraction** | On |
| Extraction | **Verify archive before extracting** | Off |
| Extraction | **Reserved space**: free space left untouched on the destination drive, in GB | 2 GB |
| Extraction | **Default destination**: next to the archive, or always inside a chosen folder, each archive in a folder named after it. **Extract here** in the right-click menu still extracts next to the archive. A chosen folder that no longer exists, or is on a drive that is not connected, is not used: the archive is extracted next to itself | Next to the archive |
| Extraction | **When a file already exists**: ask, replace (as `--replace`), skip (as `--skip-existing`), or keep both (as `--keep-both`) | Ask |
| Integration | **Show in the Explorer context menu** on Windows, **Show in the Finder context menu** on macOS, **Show in the file manager's context menu** on Linux: the right-click menu entries. macOS adds its Quick Actions turned off, so tick them once under **Quick Actions**, **Customize…** in Finder | As installed |
| Passwords | **Try saved passwords**, with the list to add to, remove from or clear; see [Saved passwords](#saved-passwords) | Off |
| Advanced | The settings file's location, and **Reset all settings** | |

The settings file is `%APPDATA%\HatchZip\settings.json` on Windows, `~/Library/Application Support/HatchZip/settings.json` on macOS and `~/.config/hatchzip/settings.json` on Linux. A missing or damaged file, or a value the app does not recognize, means the default for that setting.

## When there is not enough disk space to extract

The same 200 MB of game data (21 files), packed by the real tools, extracted on a 220 MiB disk with about 50 MB free:

| Archive | `unzip` / 7-Zip | HatchZip |
|---|---|---|
| ZIP, 180 MB | `unzip` ran out of space at file 6 of 21 | Finished, every file byte-identical |
| 7z from 7-Zip 25.01, `-ms=20m` (10 solid blocks) | Needs 380 MB | Finished in 0.64 s, every file byte-identical |
| 7z split into 5 volumes of 40 MB | Needs 380 MB | Finished; volumes deleted one at a time, peak 210 MB used |
| tar from GNU tar, 200 MB | Needs 400 MB | Finished in 0.12 s, every file byte-identical |
| 7z from 7-Zip with default settings (1 solid block) | Needs 380 MB | Refused before touching anything: one solid block can't be freed until all of it is out, so it needs 200 MB free |

| | Result |
|---|---|
| Peak disk, nearly full disk | 2.37 to 2.44 GB in use at the most, archive included, to extract 2.31 GB of files from a 1.4 to 1.6 GB archive; `unzip`, `bsdtar`, `7zz` and the stream pipes needed 3.76 to 3.97 GB |
| Time | Slower than the fastest system tool on every format measured: ZIP 13.3 s against 7.3 s for `bsdtar`, tar.xz 33.0 s against 11.9 s |
| Crash safety | Killed at both unsafe moments of a batch at many points of each format's run; every resume finished with identical output |
| Works on | Any filesystem that can shrink a file: ext4, btrfs, XFS, NTFS, APFS, and also exFAT and FAT32 USB drives |

The archive table was measured on Fedora 43, Intel Core i7-14700HX, SK Hynix NVMe SSD, warm page cache, with a 220 MiB tmpfs standing in for a full laptop disk. The peak disk and time rows are medians of 3 cold-cache runs on an Apple M6 with macOS 27.0, from [docs/benchmarks.md](docs/benchmarks.md), which has every format, the conditions and the scripts to reproduce them.

Use the [local benchmark script](docs/benchmarks.md#local-fixture-benchmark) to compare both extraction modes with installed tools on large files, tiny files and simulated photos.

The extra space HatchZip needs beyond the output is about the size of the largest single unit it can free at once: one file for ZIP and tar, one solid block for 7z. On filesystems that can punch holes (ext4, XFS, btrfs, tmpfs, NTFS and APFS), a large file stored or deflated in a ZIP, or in a tar, frees its archive bytes every 256 MiB while it is extracted: a ZIP holding one 600 MiB stored file extracted on a 950 MiB tmpfs with 367 MB free, where it needed 629 MB before. A 7z LZMA2 solid block of 512 MiB of output or more that 7-Zip wrote on 4 or more threads does the same, at the first of its restart points after each 256 MiB of output. `hatchzip check` computes the exact figure for any archive.

## Installation

### Desktop app

For a damaged or cut-off ZIP, **Recover what can be read** saves complete files in a new folder next to the archive and lists skipped entries with their reasons. [Recovery](#salvage-a-cut-off-zip) leaves the ZIP unchanged and is unavailable once in-place extraction has started.

Download from the [latest release](https://github.com/xevrion/hatchzip/releases/latest):

| System | File |
|---|---|
| Windows 10 and 11 (x64) | [`HatchZip-x64-setup.exe`](https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x64-setup.exe): installs per user, no admin rights, adds the right-click menu |
| Windows 10 and 11 (x64), MSI | [`HatchZip-x64.msi`](https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x64.msi): the same app and install as the setup, as a Windows Installer package for deployment tools and `msiexec /i HatchZip-x64.msi /qn`. Install one or the other |
| Windows 10 and 11 (x64), portable | [`HatchZip-x64-portable.zip`](https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x64-portable.zip): the same app and command line tool with nothing to install. Unzip it anywhere and run `hatchzip-gui.exe`; Settings > Integration, "Show in the Explorer context menu" adds the right-click entries for that location |
| Windows 11 (ARM64), portable | [`HatchZip-arm64-portable.zip`](https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-arm64-portable.zip): the same as the x64 portable zip, built for ARM64. The setup and the MSI are x64 and run on ARM64 through emulation |
| macOS, Apple Silicon | [`HatchZip-aarch64.dmg`](https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-aarch64.dmg) |
| macOS, Intel | [`HatchZip-x86_64.dmg`](https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x86_64.dmg) |
| Debian, Ubuntu (x64) | [`hatchzip_amd64.deb`](https://github.com/xevrion/hatchzip/releases/latest/download/hatchzip_amd64.deb): install with `sudo apt install ./hatchzip_amd64.deb` |
| Debian, Ubuntu (ARM64) | [`hatchzip_arm64.deb`](https://github.com/xevrion/hatchzip/releases/latest/download/hatchzip_arm64.deb): install with `sudo apt install ./hatchzip_arm64.deb` |
| Fedora, openSUSE | [`hatchzip-x86_64.rpm`](https://github.com/xevrion/hatchzip/releases/latest/download/hatchzip-x86_64.rpm) |
| Any Linux | [`HatchZip-x86_64.AppImage`](https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x86_64.AppImage) |

The installers also put the `hatchzip` command (and its short name `hz`) on your `PATH`. From 0.1.12 the macOS app, the dmg and the command line tool are signed with a Developer ID and notarized by Apple, so they open without a warning beyond the usual question about an app downloaded from the internet (macOS 11 or later). The first update from an earlier build may ask once more for access to protected folders, because the signature changed. The Windows installers are not code-signed yet: choose **More info**, then **Run anyway**.

### Linux file managers

In **File > Settings > Integration**, turn on **Show in the file manager's context menu**. This adds per-user actions for Dolphin, GNOME Files (under **Scripts**), Nemo, Thunar, Caja, PCManFM-Qt and COSMIC Files. Keep the AppImage in its final location before turning this on.

COSMIC Files versions with [custom actions](https://github.com/pop-os/cosmic-files/blob/667f8594689b98a51a05e02a57d624f8ad4c6380/src/context_action.rs) show the archive actions on all files and **Pack with HatchZip** on folders. COSMIC Files asks for confirmation before extraction that can remove the archive. If you have no personal action list, HatchZip copies any system presets into `~/.config/cosmic/com.system76.CosmicFiles/v1/context_actions` before adding its own actions. Turning the menu off leaves those presets in place.

If the menu is missing, right-click one archive and choose **Open with...**, then **HatchZip**. This also works on older versions with the HatchZip desktop entry installed.

### Steam Deck

Switch to Desktop Mode and download the [Linux AppImage](https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x86_64.AppImage). In Dolphin, open **Downloads**, right-click the AppImage and select **Properties > Permissions > Is executable**. Open the AppImage and choose the archive. HatchZip is not yet on Flathub.

For a game on a microSD card, put the archive and its destination on the card so extraction can reuse the space it frees. See the [Steam Deck guide](https://hatchzip.dev/steam-deck.html) for file system limits and Dolphin integration. The AppImage has not been tested on Deck hardware.

### Right-click menu on macOS

The macOS app adds its Finder entries when asked: move HatchZip to Applications, open it, and turn on **Show in the Finder context menu** in the Settings menu. The setting refuses while HatchZip runs from the disk image or from the temporary copy macOS makes of an app that was never moved, since the entries would stop working once that copy is gone. Right-click or Control-click an archive in Finder, then choose **Quick Actions** to find **HatchZip: Extract here**, **HatchZip: Extract here (keep archive)**, **HatchZip: Extract files…**, **HatchZip: Extract to a new folder** and **HatchZip: Test archive**; on a folder, **Pack with HatchZip**. macOS adds these turned off, and HatchZip leaves that system setting alone. Turn them on once: right-click an archive in Finder, choose **Quick Actions**, then **Customize…**, and tick the HatchZip actions.

The entries are Quick Action workflows in `~/Library/Services`, one per entry. They open HatchZip by its bundle identifier, so they keep working after the app is moved or updated. Turning the setting off, or running `/Applications/HatchZip.app/Contents/MacOS/hatchzip-gui --unregister-shell`, removes them, and so does `brew uninstall --cask hatchzip`. Before deleting the app by hand, turn the setting off; entries left behind can be removed by deleting `~/Library/Services/hatchzip-*.workflow`.

If the entries do not appear, check that they are turned on:

- macOS 11 and 12: System Preferences, Extensions, Finder.
- macOS 13 and 14: System Settings, Privacy & Security, Extensions, Finder.
- macOS 15 and later: System Settings, General, Login Items & Extensions, Extensions, Finder.

Services can also be turned off in System Settings (System Preferences on macOS 11 and 12), Keyboard, Keyboard Shortcuts, Services, Files and Folders.

### Quick Look preview on macOS

On macOS 12 and later, select an archive in Finder and press Space. Quick Look shows its files as a folder tree with their sizes, and whether extracting it in place, into a folder next to the archive, fits on its disk: the space needed and the space available, as `hatchzip check` counts them, without the reserved space from the app's settings. macOS tells the preview a little less free space than `hatchzip check` sees, so it errs towards not fitting. It covers the types the app opens. For a part of a split archive, an archive whose names are encrypted, one that is partly extracted, a compressed tar or compressed file larger than 512 MB, or an archive with more than 100,000 entries, it says to open the archive in HatchZip instead. It also stops reading a compressed tar after 10 seconds or 4 GiB of decoded data, counting what the tar skips, and gives up on any archive that takes over 30 seconds. Up to 2,000 rows are listed.

The preview is an app extension inside HatchZip.app, found once the app is in Applications; if Space still shows only an icon, open HatchZip once. It runs in the App Sandbox with nothing added: it reads the archive Quick Look hands it and nothing else, writes nowhere, and has no network access. It follows the system language. It can be turned off with the other Quick Look extensions:

- macOS 12: System Preferences, Extensions, Quick Look.
- macOS 13 and 14: System Settings, Privacy & Security, Extensions, Quick Look.
- macOS 15 and later: System Settings, General, Login Items & Extensions, Extensions, Quick Look.

### Command line only

Linux and macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/xevrion/hatchzip/main/install.sh | sh
```

Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/xevrion/hatchzip/main/install.ps1 | iex
```

Both download the build for your machine from the latest release, check it against its published SHA-256 checksum, and install `hatchzip` and `hz` for your user only, with the man page and shell completions. No root or administrator rights.

Every release file from 0.1.3 on carries signed build provenance. To check that a download really was built from this repository by its release workflow, wherever you got it:

```sh
gh attestation verify HatchZip-x64-setup.exe --repo xevrion/hatchzip
```

On a NAS, [run the CLI in a container](docs/nas.md) with direct access to the local volume so the archive and extracted files stay on the NAS.

### Package managers

Homebrew, Scoop, Chocolatey and winget are live. The AUR packages are coming soon; until they are listed as live here, a package under those names does not come from this project.

| System | Command | Installs |
|---|---|---|
| Arch Linux (AUR) | Not published yet. Until then, use the AppImage or the install script | App and CLI |
| Windows (winget) | `winget install Xevrion.HatchZip` | App and CLI, same as the setup |
| Linux and macOS (Nix) | `nix run github:xevrion/hatchzip` (add `#hatchzip-rar` for RAR) | CLI |
| Linux, macOS and Windows (pip) | `pipx install hatchzip` | CLI, with RAR |
| Windows (Chocolatey) | `choco install hatchzip` | App and CLI, same as the setup |
| Windows (Scoop) | `scoop bucket add xevrion https://github.com/xevrion/scoop-bucket`, then `scoop install xevrion/hatchzip` | CLI |
| macOS and Linux (Homebrew) | `brew install xevrion/tap/hatchzip` | CLI |
| macOS (Homebrew) | `brew install --cask xevrion/tap/hatchzip` | App and CLI |

### Updating

**Help > Check for updates** opens the download for the install the app is running: the setup, the MSI or the portable zip on Windows, the dmg for the Mac's architecture, and the AppImage when the app was started from one. Anywhere else it opens the [latest release](https://github.com/xevrion/hatchzip/releases/latest) so you can pick the file. The app itself makes no network connections; the browser it opens does the download.

The setup, the MSI, the portable zip, the deb and the rpm update by downloading the new file and installing or unpacking it over the old one. Replace the old AppImage with the new one, and run the install script again to update a command line installed that way.

Package manager installs update through the manager:

```sh
winget upgrade Xevrion.HatchZip
choco upgrade hatchzip
scoop update hatchzip
pipx upgrade hatchzip
brew upgrade xevrion/tap/hatchzip        # command line
brew upgrade --cask xevrion/tap/hatchzip # app
```

winget and Chocolatey install the same setup as a manual install. The app recognizes a Chocolatey install by the package folder Chocolatey keeps, and a Homebrew cask by its Caskroom folder; for those, and for Flatpak and Snap installs, **Check for updates** shows the command that updates it, with a button that copies it. A winget install leaves nothing the app can see, so it opens the setup like a manual install.

After an update, the first start shows a short **What's new** window with the main changes of the new version, from the release notes built into the app, and a button for the full release notes. It does not appear on a first install. When the version running is 60 days old or more, the start screen shows one line saying how old it is, with **Check for updates**, at most once every 14 days. Installs from the Microsoft Store, Flatpak and Snap update themselves and never show it. Both are worked out from the version and the date of the source built into the app; nothing is fetched. Settings > General turns each off.

**Automatic update checks** are off unless you turn them on. The setup, the MSI, the portable zip, the dmg and the AppImage come with a small separate program, `hatchzip-updater`; on its first start the desktop app asks once whether to check for updates automatically, and Settings > General changes the answer. When on, the helper downloads one file from GitHub at most once a day, never while an extraction or a pack runs, signed with HatchZip's release key, and the app shows **HatchZip X is available** with the release notes as plain text and **Update now**, **Later** and **Skip this version**. On Windows, macOS and Linux, **Update now** downloads the setup, the MSI, the dmg or the AppImage for the install and checks its signature (on macOS also the app's Developer ID signature and Gatekeeper's verdict), waits for the app to quit and for no other HatchZip program to run (so an extraction is never interrupted), installs it (the dmg's app and the AppImage replace the old ones in a single rename, keeping the AppImage's file name) and opens the app again. No extraction or pack can start while the update downloads. The portable zip opens the download. Installs from a store or a package manager leave updates to it, and the app shows none of this. With checks on, the 60-day reminder is not shown. [updater/README.md](updater/README.md) lists exactly what the helper sends and checks.

### With Cargo

```sh
cargo install hatchzip
```

This builds the command line tool from [crates.io](https://crates.io/crates/hatchzip). The engine is a library too: [`hatchzip-core`](https://crates.io/crates/hatchzip-core). It reads every format but RAR; `cargo install hatchzip --features rar` adds RAR support, which compiles UnRAR's C++ source under its own [license](#license) and needs a C++ compiler. Cargo builds it without this repository's patched copies of a few libraries, so a one-block `.tar.xz` and a one-frame `.tar.zst` extract only with `--keep-archive`, and a tar whose extended headers hold a line break in a value is refused.

With [cargo-binstall](https://github.com/cargo-bins/cargo-binstall), `cargo binstall hatchzip` downloads the release build for your system instead of compiling it, with RAR support, on Linux, macOS and Windows (x64; Arm on Linux and macOS).

### With pip

```sh
pipx install hatchzip
```

This installs the command line tool from [PyPI](https://pypi.org/project/hatchzip/), with RAR support, on Linux (x64 and Arm, glibc and musl), macOS and Windows (x64). `uv tool install hatchzip` and `pip install hatchzip` in a virtual environment work too. The package holds the program itself, built from the same source with the same features as the other downloads, and runs no Python code.

### With Nix

Run HatchZip directly:

```sh
nix run github:xevrion/hatchzip
```

Or install it into your profile:

```sh
nix profile install github:xevrion/hatchzip
```

The default package does not include RAR support. To enable it use the
`hatchzip-rar` variant, which includes UnRAR under its own [license](./LICENSE-UNRAR).

Run it with:

```sh
nix run github:xevrion/hatchzip#hatchzip-rar
```

You can also install it into your profile:

```sh
nix profile install github:xevrion/hatchzip#hatchzip-rar
```

### From source

With [Rust](https://rustup.rs) (the version is pinned in `rust-toolchain.toml` and installed automatically):

```sh
git clone https://github.com/xevrion/hatchzip.git
cd hatchzip
cargo build --release
```

The binaries are `target/release/hatchzip` and `target/release/hatchzip-gui` (`.exe` on Windows). Building the desktop app on Linux needs the fontconfig headers (`libfontconfig1-dev` or `fontconfig-devel`). `cargo build --release --features rar` adds RAR support, as in the release builds; it needs a C++ compiler.

### Shell completions and man page

```sh
hatchzip completions bash > ~/.local/share/bash-completion/completions/hatchzip
hatchzip completions zsh > "${fpath[1]}/_hatchzip"
hatchzip completions fish > ~/.config/fish/completions/hatchzip.fish
hatchzip completions powershell >> $PROFILE

hatchzip man > ~/.local/share/man/man1/hatchzip.1    # then: man hatchzip
```

## Android

There is no official HatchZip app for Android yet. A test build is coming, with no release date: [hatchzip.dev/android.html](https://hatchzip.dev/android.html) has the status, and progress is posted in [#117](https://github.com/xevrion/hatchzip/issues/117).

### Community ports

Other people have built Android apps on HatchZip or on its idea:

- [KaiHatch](https://github.com/biplov13b/KaiHatch) by [biplov13b](https://github.com/biplov13b)
- [CronosZip](https://github.com/jacojayy/cronoszip) by [jacojayy](https://github.com/jacojayy)
- [HatchDroid](https://github.com/rsshir60/hatchdroid) by [rsshir60](https://github.com/rsshir60)
- [Hatch](https://github.com/Xnick417x/hatchzip-android) by [Xnick417x](https://github.com/Xnick417x)
- [HatchZip-Android-fan-project](https://github.com/gamingwithrevals-arch/HatchZip-Android-fan-project) by [gamingwithrevals-arch](https://github.com/gamingwithrevals-arch)

These ports are unofficial. This project has not reviewed or tested them, so questions and bug reports about a port belong in its own repository.

## Usage

### See whether it fits

```sh
hatchzip check sample.zip --keep-free 1MB
```

```
sample.zip  2.2 MB zip, 3.5 MB uncompressed in 23 entries
  available                    348.4 GB
  freed on destination         2.2 MB
  standard extraction needs    3.7 MB
  required                     1.9 MB peak (+1.0 MB reserved)
  Does this fit?               Fits in place
  available after              348.4 GB
  note: there is also enough space to keep the archive (--keep-archive)
```

The desktop app, `check` and `extract` show the output size, available space, space the run expects to free on the destination drive, peak extra space required and the reserve. The verdict says whether the selected mode fits or how much more space it needs. If in-place extraction is unavailable, the preview explains why and shows the cost of keeping the archive. Extraction still requires choosing that option explicitly.

`check` reads the archive's index and the disk's free space and changes nothing. "Standard extraction needs" is what extracting while keeping the archive requires; when that fits too, `check` says so. `hatchzip check game.zip --keep-archive` shows the plan for keeping it. For a 7z archive with a solid block of 512 MiB of output or more, `check` adds a note on whether the block holds restart points, places where decoding could begin with nothing saved. An LZMA2 block that has them is extracted as a stream when it does not fit whole, and frees its space as it goes; one without them is released only after it is fully extracted. Finding them means reading the block, so the note spends at most one second per archive on it and, when that is not enough for the whole block, says how far it searched and reports what it found as "at least". With `--keep-archive` the blocks are not searched and there is no note. The space plan itself, in `check` and `extract`, follows the chunk headers of each such LZMA2 block to its end, with no time limit, when the archive is extracted in place on a disk that can punch holes: it can only count the space a block frees while it is extracted once it knows where the block can restart. That reads the block's packed data once.

### Extract

```sh
hatchzip extract game.zip                 # into ./game/
hatchzip extract game.zip -o D:\Games\Foo # somewhere else
hatchzip x game.7z.001                    # split archive; any part's name works
hatchzip x game.z01                       # split ZIP (game.z01, ..., game.zip); any part works
hatchzip x --parts C:\Dl\game.7z.001 E:\More\game.7z.003   # parts on two drives
```

HatchZip prints the same space plan, asks for confirmation, then extracts. When the extraction is complete, the archive has been removed and the files are in the output folder. For a split archive, each volume is deleted as soon as everything in it is extracted.

When the parts of a split archive (`.7z.001`, `.zip.001`, `.z01` ... `.zip`, or RAR volumes) are in different folders or on different drives, give them with `--parts`, in any order. The first part must be among them; a part not given is found by name next to the first part or next to a part given. A part found nowhere, or two files for one part, stops the run before anything is modified. Each part is deleted on its own drive once everything in it is extracted, and the space plan counts only what is freed on the destination's drive. The progress files are kept next to the first part, and a resume uses the parts where the run found them, so `hatchzip x C:\Dl\game.7z.001` alone continues it. `check --parts` shows the plan. A compressed tar split across folders is refused. In the desktop app, open the first part: for each part it cannot find next to the first part or next to a part already picked, it asks where that part is. A part it asks for and does not get stops the run before anything is modified.

| Option | Effect |
|---|---|
| `-o, --output <dir>` | Output folder. Defaults to a folder named after the archive, next to it. It may hold other files, but none where the archive's files go, unless `--replace` is given. |
| `--keep-archive` | Keep the archive: a normal extraction that removes nothing. Space is required for all extracted files. No confirmation is asked. |
| `--only <path>` | Extract only this entry, or everything in this folder, and keep the archive. Takes wildcards (`*`, `?`, `**`). Repeat it for several. See [Extract some entries](#extract-some-entries). |
| `--exclude <pattern>` | Leave out the entries this path or pattern matches, and keep the archive. Repeat it for several. |
| `--replace` | Replace files that already exist in the output folder. See [Extract over existing files](#extract-over-existing-files). |
| `--skip-existing` | Keep files that already exist in the output folder instead of the archive's copies. |
| `--keep-both` | Keep files that already exist in the output folder, and add the archive's copies beside them as `name (2).ext`, or the first such name not taken. |
| `--keep-free <size>` | Free space HatchZip never uses, such as `500MB` or `10GB`. Default `2GB`, so the disk never fills to zero. |
| `--wait-for-space[=<time>]` | When the disk fills during an extraction that has started, wait for free space instead of exiting, then resume as running the command again would. Checks every few seconds and gives up when one wait has lasted the time (it starts again at each stop), such as `30m`, `2h` or `90` (seconds); default `1h`. The time is attached with `=`. `Ctrl+C` stops waiting with the progress saved. An extraction that has not started because the plan does not fit is not waited for. Without the option, a run waits only on macOS and up to 60 seconds, when it runs short and only a snapshot held the archive's data. |
| `--verify-first` | Read the whole archive and check every file's checksum before deleting anything. Takes extra time, recommended for downloads you can't easily get again. |
| `--sha256 <hex>` | Read the whole archive first and stop, with nothing modified, unless its SHA-256 is `<hex>`, as a download page lists it. For a split set it is the hash of all volumes joined in order (what `cat game.7z.* \| sha256sum` prints). Skipped, with a note, when an extraction is being resumed, since the archive has been cut by then. Takes a single archive. |
| `--no-checksum-file` | Do not look for a checksum file next to the archive. Without `--sha256`, `<archive>.sha256`, `<archive>.sha512`, `SHA256SUMS`, `sha256sums.txt`, `SHA512SUMS` or `sha512sums.txt` (the first of them that lists the archive by name) is checked the same way: lines as `sha256sum` or `sha512sum` writes them, `<hex>  name` or `<hex> *name`, with `--tag` or on BSD `SHA256 (name) = <hex>`, or the hash alone in `<archive>.sha256` or `<archive>.sha512`. For a split set, a line for a volume is that volume's hash, and a line for the name without the volume number (`game.7z` for `game.7z.001`) is the hash of all volumes joined. Volumes the file does not list are not checked. |
| `--skip-damaged` | Go past damaged entries instead of stopping: what decodes of each is saved as `NAME.damaged`, and its data is then removed from the archive like the rest. Never applied unasked. See [Damaged entries](#damaged-entries). |
| `--writers <n>` | Threads that write files of 1 MiB or more when one decoder hands them over in turn, as in a solid 7z block, a compressed tar or a RAR: `auto`, `off`, or 2 to 16. `auto`, the default, is 4 on Android's primary shared storage and off elsewhere. Not for `extract -`. See [Several writers](docs/how-it-works.md#several-writers). |
| `--progress-json` | Write progress as JSON lines on standard output, for a launcher or another program that runs HatchZip; everything else goes to standard error. Requires `--yes`. See [Embedding HatchZip](docs/embedding.md). |
| `--salvage` | Recover the complete entries of a ZIP whose end is missing or whose index is damaged, such as a download that stopped early. The archive is only read. See [Salvage a cut-off ZIP](#salvage-a-cut-off-zip). |
| `-y, --yes` | Skip the confirmation prompt. Required when not run from a terminal, unless `--keep-archive` is given. |
| `--nested` | After extracting, also extract the archives among the files it wrote, one level deep. See [Archives inside an archive](#archives-inside-an-archive). |
| `-q, --quiet` | Print only errors and prompts. |

### Keep the archive

```sh
hatchzip extract game.zip --keep-archive
```

When the disk has room for the archive and all its files, `--keep-archive` extracts like any other tool and leaves the archive byte for byte as it was, for when it is needed again. The space check, path and collision checks, checksums and password handling are the same as for an extraction in place. If keeping the archive does not fit, HatchZip says so, by how much, and what extracting in place would require instead.

An interrupted run resumes like any other, and goes on keeping the archive even when resumed without `--keep-archive`. An extraction that started in place cannot switch to keeping the archive, since part of it is already removed. `hatchzip restore` on an archive being kept only discards the progress: the archive was never changed.

### Watch a download folder

```sh
hatchzip watch Downloads
hatchzip watch Downloads -o Unpacked --settle 60
hatchzip watch Downloads --once
```

Watch scans the top level of the folder. It waits until every part has kept the same size and modification time for 30 seconds, then extracts `game.zip` into `Downloads/game/` or `Unpacked/game/` with the second command. Watch always keeps the archive. For in-place extraction, run `hatchzip extract` manually once the download is known to be complete. Use a folder where the downloader publishes finished files by renaming them. A stalled download can look complete.

`--once` records what it sees, processes ready archives and exits. Run it periodically so new downloads get a second observation. Watch remembers successes and failures across restarts. See [Watching downloads](docs/watch.md) for receipts, passwords, systemd and Docker.

### Damaged entries

An entry whose data does not decode stops the extraction where it is: the entries after it in the archive are out, that entry and everything before it are still in the archive, and the progress is saved. One failed decoding does not show that the archive is damaged there, so the message says to run the same command again: if it stops at the same entry, the entry is damaged in the archive. From there, `hatchzip restore` turns what is left back into an archive other programs can open, the damaged entry included. The one case where it cannot is a large entry that was being extracted while its archive bytes were freed behind it: part of it is out and its archive data released, `restore` refuses that state, and the ways on are `--skip-damaged` or leaving everything as it is.

```sh
hatchzip extract game.zip --skip-damaged
```

With `--skip-damaged` the extraction goes on instead. What decoded of a damaged entry is saved as `NAME.damaged`, never under the entry's own name and never over an existing file, and every other entry is extracted as usual. The run ends with a list of every damaged entry and how many of its bytes were saved, leaves the same list in the output folder as `hatchzip-damaged-entries.txt`, and exits with status 6:

```
2 entries are damaged in the archive and were not extracted whole:
  game/data/deflated.bin: 196548 of 400000 bytes saved as game/data/deflated.bin.damaged (its data could not be decoded past that point)
  game/data/stored.bin: all 200000 bytes saved as game/data/stored.bin.damaged (the data does not match its checksum, so part of it is wrong)
Their data was removed from the archive with the rest, so the .damaged files are all that is left of them.
This list is saved in out/hatchzip-damaged-entries.txt.
```

This cannot be undone. Extracting in place removes a damaged entry's data from the archive like every other entry's, so afterwards no other program can try to read it, and `restore` cannot bring it back. So the flag is never applied unasked, it is part of the confirmation, and an interrupted extraction goes past damage only when the flag is given again. With `--keep-archive` nothing is removed from the archive, so nothing is lost by it. A `.damaged` file holds what decoded and nothing more: a file that fails its checksum has wrong bytes somewhere in it, and one that stopped decoding ends shortly before the point where its data stops decoding: less than a kilobyte before it, or up to a megabyte for a large entry that was extracted while its archive bytes were freed. It is read back before its entry is removed from the archive, like every file a run writes.

A solid 7z block is one stream that decodes only in order, and the rule there has two halves:

- A file that decodes to its end and only fails its checksum does not end the block. It is saved whole as `NAME.damaged`, and every file after it is extracted and judged by its own checksum. This is what 7-Zip itself does with such a block.
- Where the block's decoder itself fails, nothing after that point can be decoded. The files before it are extracted, the file it happened in is saved as far as it decoded, and the files after it in that block are lost with nothing saved. The confirmation says so before anything is removed, whenever the archive has solid blocks.

Before an entry is given up on, its unit is decoded a second time, and it has to fail at the same entry, in the same way, at the same byte. That rules out a fault that does not repeat on a second read, including a misread the operating system's cache kept: on a local drive the second pass reads the archive from the disk, past the cache. On a network share, a FUSE or overlay file system (Android's shared storage among them), or where the system refuses to read past its cache, it cannot, so an entry that fails there is never taken for damaged: the run stops with nothing cut, and the archive can be copied to a local drive and extracted there. It does not rule out a failing drive that returns the same wrong bytes every time. A large entry that was being extracted while its archive bytes were freed can only be decoded again from its last resume point, and its line in the list says from which byte. While going past damage, each solid block is decoded on one thread, which is slower for LZMA2 blocks that could use several: extracting a 287 MB solid LZMA2 7z in place with a release build took 6.85 to 7.07 s with the flag and 3.24 to 3.46 s without it, about 2.1 times as long. A 222 MB ZIP showed no measurable difference.

What it covers:

| Archive | With `--skip-damaged` |
|---|---|
| ZIP entries that are stored or deflated, also in split and self-extracting archives | Each damaged entry is saved, every other one extracted |
| 7z, one file to a block, stored or in LZMA, LZMA2, bzip2, Deflate or PPMd, with or without a BCJ or Delta filter | The same |
| 7z solid blocks in those methods | A file that only fails its checksum is saved whole and the rest of the block is extracted. A decoder failure loses the files after it in that block |
| tar | Accepted, but a tar has no checksums, so damage in a file is not detected with or without it |
| `.tar.gz`, `.tar.bz2`, `.tar.xz`, `.tar.zst` | Refused: the stream is checked whole before anything is extracted, so damage stops the run with the archive untouched |
| RAR 5 and RAR 4, single files and volume sets | Each damaged file is saved, every other one extracted. Only UnRAR's error for damaged data counts; a volume it cannot read stops the run |
| Encrypted RAR 5 (`rar -p`, `rar -hp`) | The same: RAR 5 proves the password for each file before decoding it, so what fails after that is damage |
| Solid RAR, encrypted RAR 4 and other encrypted archives | Refused: a wrong password fails an entry exactly as damage does, and in a solid RAR nothing after a damaged file can be decoded |
| Together with `--replace`, `--skip-existing` or `--keep-both` | Refused: the flags cannot be combined |

A ZIP entry in another method (bzip2, zstd, LZMA and so on) and a 7z block in Zstandard, Brotli or LZ4 are never taken for damaged, and stop the run as before: those decoders can refuse valid data, which reads the same. Neither is a decoder that ran out of memory, or a read the system failed. Nor is a decoder failure in the read that would hand out the last bytes of an entry, or one after the last entry of a 7z block is out, such as in the end marker of its stream: the LZMA2 decoder reports a damaged end of its data in place of bytes it already decoded, so the entry may be whole, and 7-Zip then writes it whole. The run stops there as without the flag, with nothing removed. Damage to the archive's index or headers is refused before anything is extracted, with or without the flag, and a volume that goes missing during a run stops it as a failed read. With `--verify-first`, the damage is listed before the confirmation and before anything is removed. An archive that holds an entry named `hatchzip-damaged-entries.txt`, or an entry named like another one plus `.damaged`, refuses the flag. The desktop app has no setting for it, and does not continue an extraction that was run with it: such an extraction is completed from the command line.

### Salvage a cut-off ZIP

A ZIP keeps its index, the central directory, at the very end. When a download stops early, that index is the part that is missing, and archivers refuse the whole file ("unexpected end of archive"), though most of its entries are there. HatchZip refuses it too, and says that `--salvage` may help:

```sh
hatchzip extract partial.zip --salvage
```

With `--salvage`, the archive is read from the front, one local header after another, the way it was written. HatchZip recovers stored, Deflate, Bzip2 and Zstandard entries only when the header, name and data are complete and the CRC-32 and sizes match. ZIP64 sizes are read from the header's ZIP64 field.

When the header omits the sizes, HatchZip checks the data descriptor at the end of the Deflate or Bzip2 stream, or after the last Zstandard frame, including any skippable frames. For a stored entry, the end is the first descriptor whose CRC-32 and sizes match the bytes before it. A damaged entry in the middle does not stop the scan. HatchZip uses the entry's size to find the next header or searches for its signature if the size is unknown.

```
Salvaged 2 files (300.0 KB) and 1 folder into partial.
1 entry could not be salvaged:
  d/b.txt (at byte 300242): the archive ends inside it
The archive ends at byte 301000 without its index (central directory), so entries stored after that point are not in the file.
This list is also in partial/hatchzip-damaged-entries.txt.
The archive was not modified.
```

HatchZip lists skipped entries on screen and in `hatchzip-damaged-entries.txt` in the output folder. This includes incomplete entries, entries that fail decoding or the CRC-32 check, encrypted entries, entries in other methods such as LZMA and Deflate64, and stretches of bytes without a readable header. Nothing of a skipped entry is written, not even under another name. The run exits with status 6 when anything was skipped, and also when the file ends before the index, since entries stored after that point are gone without a name to list. It exits with 0 only when every entry was written and the scan reached the index.

The archive is opened for reading only and never changed, so `--salvage` always keeps it, and it cannot be combined with `--only`, `--replace`, `--skip-existing`, `--keep-both`, `--skip-damaged`, `--verify-first` or `--nested`. Each file is written under its name plus `.hatchzip-part`, flushed, and only then renamed to its own name, and nothing in the output folder is ever replaced: an entry whose path is taken is listed as skipped, unless the file there has the entry's size and CRC-32, as an earlier salvage into the same folder left it, which is counted as already there. Salvage installs no Ctrl+C handler: stopped or killed, it leaves the file it was writing as `<name>.hatchzip-part`. The next run never removes that file; it lists the entry with the part file's path, to delete before running again. Names are checked as in any extraction: a name that would leave the output folder (`../`), one this system cannot create, and a path through a link are refused and listed. Files get their modification time. Permissions and symbolic links are recorded only in the index: where the run reaches it, even cut, the records there give files their Unix permission bits and make links as extraction makes them; without it a symbolic link comes out as a small file holding its target. Before each file, the free space must exceed `--keep-free` plus the file's size when the header gives it. Give a split set by its first volume (`.zip.001`, `.z01`): its volumes are read joined, as far as they go.

### Extract some entries

```sh
hatchzip list game.zip
hatchzip extract game.zip --only docs --only bin/tool.exe
```

`--only` takes a path as `list` shows it: a file, or a folder with everything inside it. Only those entries are extracted, with the folders above them; nothing else is written. `--only` implies `--keep-archive`, since the entries left out stay in the archive, so the archive is left byte for byte as it was and the space check counts only the selected files. A path that is not in the archive is refused before anything is written.

A path may hold wildcards, matched against the names `list` prints, with `/` between folders:

| Wildcard | Matches |
|---|---|
| `*` | Any run of characters within one name, so `*.txt` is the `.txt` files at the top of the archive |
| `?` | One character, so `file?.txt` matches `file1.txt` |
| `**` | Any number of folders, none included, so `**/*.txt` is every `.txt` file and `docs/**` is `docs` with everything inside it |

`--exclude` takes the same paths and patterns and leaves out what they match: from every entry, or with `--only`, from what `--only` picks. Like `--only` it implies `--keep-archive`. A pattern that matches a folder takes everything inside it. Quote patterns so the shell does not expand them:

```sh
hatchzip extract game.zip --only '**/*.txt'
hatchzip extract game.zip --exclude 'docs/**' --exclude '*.log'
hatchzip extract game.zip --only 'data/level?/**' --exclude '**/*.tmp'
```

Matching is case-sensitive, so `*.TXT` does not match `readme.txt`. `[` and `]` are plain characters, and `*` and `?` cannot be escaped: a name holding one is matched by the wildcard too.

An `--only` pattern that matches no entry is refused before anything is written ("'*.mkv' matches no entry in game.zip"), and so is a selection that excludes everything. An `--exclude` pattern that matches nothing, such as `'**/Thumbs.db'` on an archive without one, is noted ("'**/Thumbs.db' excludes nothing") and the run goes on. A folder whose entries are all picked is recorded as the folder, so a wide pattern over a large archive keeps the progress file small.

A hard link brings its target along, since the link is made from the extracted target. A symbolic link is extracted as it is, even when what it points to is left out. An interrupted run resumes with the same entries, with or without `--only`, since the progress file records the entries picked, not the patterns. Running the same command again resumes; resuming with entries that are not part of the selection, or with `--exclude` matching an entry still to extract, is refused. It takes one archive at a time.

### Extract over existing files

```sh
hatchzip extract patch.zip -o "D:\Games\Foo" --replace
```

HatchZip does not overwrite files. For a single archive, when a file already exists in the output folder, extraction is refused before anything is changed, unless `--replace`, `--skip-existing` or `--keep-both` is given, as for a game patch or a mod extracted over an installed game. In the desktop app, HatchZip asks about each file instead: **Replace**, **Skip**, which keeps the existing file, or **Keep both**, which adds the archive's copy beside it as `name (2).ext`, with an option to do the same for the rest.

When the archive is removed during extraction, a skipped file's copy in the archive is not kept: it is extracted, then discarded, and the existing file stays.

With `--keep-both`, the existing file stays under its name and the archive's copy is added beside it as `name (2).ext`, or the first such name not taken (`backup (2).tar.gz`, `game (2).7z.001`), as **Keep both** does in the desktop app.

With `--replace`, before anything is extracted, every existing file or link at the path of a file in the archive is moved into a `.hatchzip-replaced` folder inside the output folder, keeping its relative path. The move is a rename on the same disk, so it needs no extra space and no data is copied; a link is moved, never followed. The replaced files are deleted when the extraction completes, and the ones to keep are moved back. The space plan is unchanged: the replaced files keep their space until the end.

- An interrupted run resumes as usual, with or without `--replace`: the progress file records that files were moved aside.
- `hatchzip restore` moves the replaced files back to where they were. An extraction in place is the exception: a file already extracted there is no longer in the archive, so the file it replaced stays in `.hatchzip-replaced`, and restore says how many did. With `--keep-archive`, every replaced file goes back.
- A folder is never replaced: a folder where the archive has a file, or a file where it needs a folder, is refused as before. So is a link on the way to any path, and an archive that contains `.hatchzip-replaced` itself.

### Several archives

```sh
hatchzip extract a.zip b.7z c.tar.gz
```

The archives are extracted one after another, each into its own folder, or all into the folder given with `-o`. The space for each one is checked just before it starts, so the space one archive frees is available to the next. The first archive that does not complete stops the run, and HatchZip lists which archives were extracted, which one stopped and whether its progress is saved, and which were not started; the exit status is that archive's. `check`, `test` and `list` also take several archives, go through all of them, and exit with the status of the first one that did not succeed. Naming every volume of a split archive, as a shell pattern like `game.7z.*` does, counts as that archive once.

#### Google Takeout and other export sets

For independent ZIPs that share a folder such as `Takeout/Google Photos`, run this in the download folder, adjusting the filename pattern to match only that export.

```sh
hatchzip extract takeout-20261230T000000Z-*.zip -o out --keep-both
```

Each ZIP is removed as it extracts. Files at the same path are kept once if their sizes and bytes match. With `--keep-both`, different copies get numbered names. Without it, a difference stops the run before that ZIP is changed. The desktop app offers **Extract into one folder** when **Extract to a folder** detects a set and keeps different copies side by side.

### Passwords

For an encrypted archive, HatchZip asks for the password with hidden input and proves it on one file before anything is deleted. With several archives, a password typed at the prompt is tried first on each next encrypted archive, so archives that share a password are asked for once; the prompt comes back only for an archive it does not open. That password is kept in memory for the one command and never written anywhere, so a resumed run asks again.

Without a terminal, the password comes from one of these, and only one can be given:

```sh
hatchzip extract a.zip b.7z --password-file ~/.config/backup-pass   # first line of a file
printf '%s\n' "$PASS" | hatchzip extract a.zip --password-stdin --yes # first line of standard input
HATCHZIP_PASSWORD="$PASS" hatchzip extract a.zip --yes               # environment variable
hatchzip extract a.zip --password 'secret'                          # visible to other programs
```

Each is used for every archive of the command, and the line ending of the first line is dropped. On Linux and macOS, `--password-file` refuses a file that every user of the computer can read; `chmod 600` it. With `--password-stdin` HatchZip never prompts, so a wrong password ends the run with status 5, and extraction needs `--yes` or `--keep-archive`, since standard input can no longer confirm it. `--password-file` and `--password-stdin` take precedence over `HATCHZIP_PASSWORD`.

#### Saved passwords

A list of passwords can be kept in the system's password store: the login keychain on macOS, Credential Manager on Windows, and the Secret Service (GNOME Keyring, KWallet, KeePassXC) on Linux. It is never written to a file, and no command prints a saved password.

```sh
hatchzip passwords add                          # type it with hidden input, or pipe it in
hatchzip passwords list --count                 # how many are saved
hatchzip extract game.rar --saved-passwords     # try them before asking
hatchzip passwords remove                       # type the one to remove
hatchzip passwords clear                        # remove them all
```

With `--saved-passwords`, an archive that needs a password is tried with the one given, if any, then each saved password, most recently added first, then the prompt. Each is proven on one encrypted file exactly as a typed password is, before anything is touched, and a wrong one is passed over without a message. If none opens the archive and there is no terminal to ask on, the run ends with status 5. The list is only read with `--saved-passwords`, so scripts behave as before. It holds up to 100 passwords. Each one tried costs a password check: a 7z derives its key in a fraction of a second, while an encrypted RAR 4, or data stored without compression, has its smallest file decoded whole for each, so a long list makes an archive none of them opens slower to reach the prompt. `restore` takes `--saved-passwords` too.

The desktop app uses the same list under Settings, Passwords, off by default. Turned on, saved passwords are tried before the prompt, and the prompt offers "Remember this password", which adds the password to the list once it has opened the archive. A Flatpak or snap without access to the Secret Service says so instead of saving anything.

### Archives inside an archive

```sh
hatchzip list bundle.zip --nested
hatchzip list bundle.zip --nested=2 --json
hatchzip list bundle.zip --nested-all
```

`list --nested` shows paths such as `bundle.zip!/inner.7z!/file.txt` without writing files or changing the archive. It looks inside ZIP, 7z, tar and compressed tar files, up to three levels by default. Use `--nested=DEPTH` for one to eight levels. `--nested-all` also looks inside ZIP-based documents and packages with the extensions `.docx`, `.xlsx`, `.jar`, `.apk` and `.epub`.

HatchZip reads tar entries as streams. Nested ZIP and 7z archives share a 64 MiB buffer for seeking. When a ZIP fits, HatchZip reads its central directory to distinguish Unix symbolic links from files. Larger ZIPs are read as streams. If a local header lacks the attributes needed to tell the two apart, the kind is shown as unknown. A streamed ZIP entry with no local size can stop that branch. A 7z archive that does not fit is skipped.

The nested walk allows 4 GiB of reads across decoding layers, 30 seconds, 100,000 entries, 16 MiB of paths and up to 200 times expansion. The initial compressed tar scan has its own byte, time and entry limits. The listing names the limit that stopped inspection. The summary counts the outer archive alone.

To extract the archives inside as well, use the separate, one-level extraction option.

```sh
hatchzip extract bundle.zip --nested
```

With `--nested`, once the archives given are extracted, HatchZip looks among the files they wrote for archives and extracts those too, each into its own folder next to it. A file counts as an archive only when its name has an archive extension and its contents start with that format's signature, so a `.jar` or a `.docx` is left alone. A `.tar.xz`, `.tar.zst`, `.tar.gz` or `.tar.bz2` has to start with a tar header; a bare `.xz`, `.zst`, `.gz` or `.bz2` is never extracted, even one holding a tar: those are mostly logs, man pages and web assets, and extracting one in place removes a file gzip may not write again byte for byte. It goes one level deep: archives inside those are not looked for. A split set counts once, by its first volume. Only files the run wrote are considered, never files that were already in the output folder. `--keep-both` and `--skip-existing` apply to the nested archives as well; `--replace` does not, so a nested archive never replaces a file.

HatchZip lists the archives it found and asks once before extracting them, since each one is removed during its extraction; `--yes` skips the question. With `--keep-archive`, they are kept too and nothing is asked. As with several archives, the first one that does not complete stops the run. The desktop app offers to extract the archives it found on the completion screen.

### From a pipe

A tar, `.tar.gz`, `.tar.bz2`, `.tar.xz` or `.tar.zst` can be extracted from standard input as it downloads, so the archive is never stored on disk and only the extracted files need space:

```sh
curl -L https://example.com/src.tar.gz | hatchzip extract - -o src
```

HatchZip does not open the URL: the pipe brings the bytes. The format is told from the first bytes, and without `-o` the files go into the current folder. A ZIP or 7z keeps its index at its end, which a pipe delivers last, so it is refused with nothing written; save it to a file and extract that.

A pipe cannot be resumed. Each file is flushed before it gets its own name, so a file under its own name is always whole. On Linux a file has no name at all until then, so a run that stops leaves nothing half-written behind, and two runs into one folder cannot harm each other. Elsewhere, and on Linux file systems that can't do this, each file is written under its name plus `.hatchzip-pipe` and renamed. Anything already at an entry's path is kept as it is and listed at the end. If a run stops (`Ctrl+C`, a dropped connection, a full disk), the same command downloads the stream again and adds only what is missing, without touching the files already there.

The size of a stream is not known before it ends, so there is no space plan. Before each file, its size from the tar header plus `--keep-free` is checked against the free space. The run stops with status 3 at the first file that does not fit, or when the disk fills while a file is being written, and keeps the files before it. A stream that ends before the tar's end marker, or whose compression does not decode to its end, exits with status 4.

### From a URL

HatchZip itself never touches the network. To extract an archive straight from a URL, [HatchZip Link](https://github.com/xevrion/hatchzip-link) is a separate tool built on the same engine: it checks whether the archive fits before downloading it, resumes an interrupted download, verifies it, then extracts it in place.

```sh
cargo install hatchzip-link
hatchzip-link --check https://example.com/dataset.zip -o data
hatchzip-link https://example.com/dataset.zip -o data
```

### Stop and resume

Press `Ctrl+C` and HatchZip finishes the files it is writing, saves its progress and exits. A second `Ctrl+C` quits immediately, which is also safe. To continue, run the same command again:

```sh
hatchzip extract game.zip
```

The same applies after a crash, a power cut, or running out of space because something else filled the disk. With `--wait-for-space` the command waits for free space and resumes by itself instead, and the desktop app always does; its Pause button stops the wait with the progress saved. Progress lives in small files next to the archive: `game.zip.hatchzip` and `game.zip.hatchzip-tail`, and `game.zip.hatchzip-folders` when the archive's folders have permissions or times to set. **Do not delete them while an extraction is unfinished**: they hold the archive's index, which is no longer inside the archive itself.

Anyone who supplies an archive could also supply progress files next to it, so HatchZip follows them only to the archive's own files, and only for an extraction started on this computer. Every extraction notes its output folder in your user profile, outside the archive's folder, so a resume on the same computer needs no options, and progress files without that note are refused. That includes an extraction HatchZip 0.1.5 or earlier started in the default folder, before the note existed, and one started on another computer: delete its progress files if you did not start it, or finish it with the release or computer that started it. An archive that holds files named like progress files is refused.

### Stop for good

To give up on an unfinished extraction instead, restore the archive:

```sh
hatchzip restore game.zip
```

What is left of the archive becomes a normal archive again, holding exactly the entries not yet extracted, which 7-Zip, WinRAR, `unzip` or `tar` open as usual. The files already extracted stay in the output folder. A file there that was changed or replaced after the run is left as it is, and restore names it. Restore only appends a new index, so it needs only the free space that index takes, and if it is interrupted, running it again finishes it.

### List and test

```sh
hatchzip list game.7z    # what's inside, with sizes
hatchzip test game.7z    # read every file and verify its checksum, writing nothing
```

Plain tar has no checksums for file contents, so `test` on a tar only proves every file can be read in full.

On a partly extracted archive, `list` and `check` count only the entries still in it and give the archive's current size next to its original size, and both say how to finish (`hatchzip extract`) or stop (`hatchzip restore`). Once part of the archive's data is released, which `restore` can't undo, they offer only `extract`. A folder given to `list`, `check`, `test` or `extract` is refused as not an archive, with a pointer to `hatchzip pack`.

### Find archives that are already extracted

```sh
hatchzip cleanup Downloads
```

```
game.zip  276.1 MB
  identical: all 2061 entries are in game
tools.7z  188.6 KB
  different: 1 differs, such as d1/f1.json; 122 identical, in tools
private.zip  109.4 KB
  skipped: give its password to check it

276.1 MB in 1 archive, whose contents are all on disk. Nothing was removed.
```

People extract an archive, with any program, and keep it. `cleanup` finds those archives in a folder (the current one if none is given) and proves it: every entry is decoded and compared byte for byte with the file on disk. An archive is identical only when every entry passed. Nothing is modified or removed.

- The contents are looked for in the folder named after the archive, then in the archive's own folder, then in each `--into FOLDER` and the folder named after the archive inside it.
- Only archives directly in the folder are checked, not those in folders below. A `.jar`, a `.docx` or a bare `.gz` is left alone, but any archive can be given by its path.
- Files of your own next to the extracted ones do not matter. A file you changed since makes the archive different, since the archive may hold the only original.
- Not compared, and gone with the archive if you delete it: times, permissions, owners, access control lists and comments.
- An archive that holds anything besides its files is skipped, such as data after a tar's end or between a ZIP's entries, an NTFS stream in a RAR, or extended attributes in a tar's headers. So is every `.iso`, `.dmg` and `.rpm`, since HatchZip can't tell what all of their bytes are.
- Files that are only in the cloud are not read, since that would download them. An archive that changed within the last minute, has a partial download next to it, is being extracted, is damaged or is encrypted without its password (`--password`, `--password-file`, `--saved-passwords`) is skipped with the reason.
- When `backup.zip` holds `game.zip` and `game.zip` is also next to it, only the larger one counts as space to free: the other is then the copy that stays.
- Archives made on a Mac often hold `._` files, which carry extended attributes and resource forks. Apple's extractors turn them back into attributes, so an archive extracted that way is listed as identical but for its Mac metadata, which was not compared.

`--json` prints the result for scripts ([Machine-readable output](#machine-readable-output-json)). How the comparison works and what it proves is in [How it works](docs/how-it-works.md#finding-archives-that-are-already-extracted).

### File names from Japanese, Chinese, Korean and Russian systems

ZIPs made by Windows Explorer, WinRAR and older tools on Japanese, Chinese, Korean, Russian or Turkish Windows store names in the system's code page without saying so. Most tools read such names as CP437 and show garbled text. HatchZip looks at every such name in the archive together and reads them as CP932 (Shift-JIS), GBK, Big5, EUC-KR, CP866 or CP857 when the names leave no doubt; otherwise it keeps CP437, as before. Names marked as UTF-8, or carrying an Info-ZIP Unicode Path field that matches them, are always read as UTF-8. `check`, `extract` and `list` say which encoding was used when it is not CP437.

To choose the encoding yourself:

```sh
hatchzip list old.zip --name-encoding cp932
hatchzip extract old.zip --name-encoding gbk
```

`--name-encoding` takes `cp437`, `cp932` (or `shift_jis`), `gbk` (or `cp936`), `big5` (or `cp950`), `euc-kr` (or `cp949`), `cp866`, `cp1251`, `cp857` and `utf-8`. When given, it applies to every unflagged non-ASCII name, including ones whose bytes happen to be valid UTF-8. An interrupted extraction resumes with the encoding it started with, and refuses a different one.

The desktop app detects the encoding the same way. For a ZIP with such names, the contents view shows **File name encoding** under the archive's name, set to the encoding the names were read in, such as "Japanese (Shift JIS / CP932)". Choosing another one reads the names again, so the list shows them as they will be extracted, and the extraction, **Extract selected…** and dragging rows out use that choice. After a run that leaves the archive without progress files, such as one that keeps it, Back shows it again in the encoding picked for it, and then also keeps a destination folder chosen with Browse. A partially extracted archive keeps the encoding its extraction began with, and the list cannot be changed. Archives whose names are marked as UTF-8 show no list.

### Compress one file with Zstandard

On the command line, run `hatchzip pack dump.sql --keep-source --format zst` to write `dump.sql.zst`. Add `--check` to see the space required without writing. The original file stays in place, so the whole output must fit.

HatchZip writes independent frames with content sizes and checksums, then decodes the stream and compares it with the source before giving it its final name. A raw Zstandard stream stores the file's bytes without its name or metadata. For example, with `-o copy.zst`, the extracted file is named `copy`.

### Pack a folder into a ZIP or 7z archive

`pack` writes a ZIP by default. Every run names one of two modes. `--keep-source` keeps the folder unchanged, so free space is required for the whole archive. `--remove-sources` removes each file once it is safely in the archive, for a folder there is no room to copy; see [Pack a folder there is no room to copy](#pack-a-folder-there-is-no-room-to-copy). Neither is a backup: an archive on the same disk as its files is one copy of them, and after `--remove-sources` it is the only copy.

```sh
hatchzip pack old-site --keep-source --check            # what would be packed, and the space it needs
hatchzip pack old-site --keep-source -o old-site.zip    # pack it; old-site is kept unchanged
hatchzip pack old-site --keep-source --format 7z        # write old-site.7z and keep the folder
hatchzip pack old-site --keep-source --format 7z --encrypt  # write an encrypted old-site.7z
hatchzip pack old-site --keep-source --store            # store files without compressing them
hatchzip pack old-site --keep-source --level 9          # deflate level, 1 (fastest) to 9 (smallest)
```

On the command line, `--format 7z` with `--keep-source` packs regular files and folders, including empty ones. Each non-empty file gets its own LZMA2 block so in-place extraction can free the space for that file as soon as it finishes. Compressing to 7z takes more memory than ZIP: 550 MiB at most in measurements on 4 cores, with files of 16 MiB and more that do not compress. HatchZip also decodes each block to check its CRC before giving the archive its final name. Use ZIP for symbolic links, `--level`, `--store` or `--remove-sources`. With `--encrypt`, every block and the archive's index are AES-256 encrypted, so names, sizes, modes and times need the password too; 7-Zip and HatchZip open it with the same password. See [Pack with a password](#pack-with-a-password).

In the desktop app, **File**, **Pack a folder…** opens a pack screen that shows the space each mode needs, with a choice of ZIP or 7z; 7z keeps the folder. Right-clicking a folder and choosing **Pack with HatchZip** opens the same screen for that folder, once the right-click menu is on (under **Quick Actions** on macOS). The folder is kept unless **Remove files from the folder as they are packed** is ticked and the folder's name typed to confirm.

In a ZIP, every file, folder (empty ones included) and symbolic link inside the folder becomes an entry, with its path relative to the folder, its modification time and its Unix permissions. Files are compressed with deflate at level 6 unless `--store` or `--level` is given, and a file deflate would make larger is stored. ZIP and 7z compression use up to 16 cores. Use `--threads N` to limit compression to fewer cores, or `--threads 1` to compress on the calling thread. The 7z writer also limits parallel work according to available memory. Without encryption, the same input produces identical archive bytes regardless of the number of cores. Encryption uses fresh randomness on each run. ZIP64 is used where a file, the archive or the number of entries needs it. Without `-o`, the archive is the folder's name plus `.zip`, next to the folder. Before the archive gets its name, it is read back with the reader extraction uses, and every entry must come back at the path it was packed from, so HatchZip extracts the result in place like any other ZIP. 7-Zip, Info-ZIP `unzip`, `bsdtar`, macOS `ditto` and Python's `zipfile` read it too, ZIP64 included; Windows Explorer has not been tried yet.

When writing a ZIP with `--keep-source`, HatchZip skips files that change while they are packed or cannot be read. It packs the rest, lists the skipped files at the end and exits with status 1. When writing a 7z archive, HatchZip stops and removes the partial archive if a source file changes or cannot be read.

With `--keep-source`, HatchZip writes to a locked temporary file such as `old-site.zip.hatchzip-pack-part` or `old-site.7z.hatchzip-pack-part`. It flushes the file to disk and checks that its own reader can open the archive for in-place extraction before renaming it to `old-site.zip` or `old-site.7z`. The rename never replaces an existing file. `Ctrl+C` stops the run and removes the partial archive.

After a crash, the next run removes the temporary file only if no other run holds it and it is empty or starts with the signature of the requested format. Otherwise HatchZip leaves the file alone and refuses to start.

Refused before anything is written:

- an archive inside the folder being packed;
- the root of a drive, a mount point, the system's own folders (such as `/usr`, `/System`, `C:\Windows`, `Program Files`) and the home folder taken whole, or a folder that holds one of them; a folder inside the home folder is fine;
- another drive mounted inside the folder, and on Windows junctions and reparse points other than symbolic links;
- cloud placeholders whose data is not on the disk (OneDrive Files On-Demand and offline files on Windows, iCloud Drive placeholders on macOS);
- devices, pipes and sockets, names that are not valid Unicode, and files named like HatchZip's progress files;
- names that would not come back under the same name: a backslash, which ZIP readers take for a folder separator, a colon (a `/` in a Finder name), which they take for a drive, and names extraction refuses on this system.

In ZIP, a symbolic link is stored as a link and never followed. Links whose targets are outside the folder, such as `/etc/hosts` or `../../elsewhere`, are stored as they are and listed, since the archive does not hold what they point to. With `--keep-source`, hard links are packed as separate files.

`--check` lists the counts, free space and an upper bound on the archive size. For ZIP this includes headers and the most that deflate can expand the data (up to an eighth more at level 1). For 7z it allows for the files stored uncompressed, LZMA2 chunk headers, file names and the archive index. It writes nothing and exits with status 3 when the upper bound exceeds the free space.

### Pack a folder there is no room to copy

`pack --remove-sources` removes each file from the folder once it is safely in the archive, so the folder and its archive never have to exist in full at the same time. Free space is required for the largest file, the archive's index and the journal, not for the whole archive. **It removes your files**, directly and not to the trash, and when it is done the archive is the only copy. **This is not a backup.** Keep another copy of anything you cannot replace.

```sh
hatchzip pack old-site --remove-sources --check    # what it would do and need; changes nothing
hatchzip pack old-site --remove-sources            # asks for the folder's name, then packs and removes
hatchzip pack --restore old-site.zip               # stop for good and put the files back
hatchzip pack --finish old-site.zip                # stop where it is; nothing more is removed
hatchzip pack photos music notes.txt --remove-sources -o old.zip  # several items of one folder
```

In a terminal the run says that the files are permanently removed and that the archive becomes the only copy, and goes ahead only when the folder's name is typed, or the archive's name when several items are packed. `--yes` skips the question and is required outside a terminal.

It works in batches sized to the free space:

1. A batch of files is compressed into `old-site.zip.hatchzip-packing` and flushed to disk.
2. Every entry of the batch is read back from the archive, decoded, and compared byte for byte with its file, read again.
3. The journal `old-site.zip.hatchzip-pack` records the batch and is flushed. Each batch is appended to it rather than rewriting it, so its writes stay small however many files the folder holds.
4. Only then are the batch's files removed, each only if it is still the file that was compared.

When everything is packed, the index is written and read back, the archive gets its name, and the folders left empty are removed. After `Ctrl+C`, a crash or a full disk, run the same command again: it resumes from the journal, and compares every file an interrupted batch had not yet removed with the archive before removing it. Do not delete the two `old-site.zip.hatchzip-pack*` files while a pack is incomplete; the one ending in `-packing` holds the files already removed. `pack --restore old-site.zip` stops instead: the archive is completed with what was packed so far and extracted in place back into the folder. The folder is yours and may be in use meanwhile, so the restore never deletes or writes over a file it finds there unless that file holds exactly the bytes the archive holds for that name. A file that changed after it was packed, or that was put there since, keeps its name, and the archive's copy comes back next to it with a number added, as `report (2).pdf`. This holds when the restore is interrupted and run again, however much later.

`pack --finish old-site.zip` stops where the pack is and removes nothing more: the archive becomes a normal ZIP of the files packed so far, and what is still in the folder stays there.

A resume removes files, so it only follows a journal this computer recorded starting, in the profile of whoever started it. If that record is gone (the drive was moved to another computer, another user runs the command, the profile was reset), the pack and a plain `--restore` refuse and remove nothing. `pack --finish old-site.zip` still works, and so does `pack --restore old-site.zip --into old-site`, which names the folder to put the files back into. Neither deletes, writes over or changes anything already in a folder: `--finish` only reads the folder, and `--restore --into` adds the archive's files to it, keeps every file it finds there as it is (one that differs gets the archive's copy next to it, as `report (2).pdf`), and sets permissions and times only on the folders it creates. If the folder was moved, `pack --finish old-site.zip --into <folder>` names where it is now.

Every file is read twice, once to compress it and once to compare it, and the archive is read back once. A file that changes while it is packed or cannot be read is left in the folder and listed at the end. So is, on Windows, a file another program holds open: one it does not share for reading is not packed, and one it does not share for deletion is packed and stays. The exit status is then 1, as it is for a file `--keep-hard-links` kept: 0 says the folder went into the archive whole. Status 3 from a disk that filled during the run does not mean nothing changed: the batches before it are packed and their files removed, and the same command goes on once space is free.

Refused before anything is touched, besides what every pack refuses:

- an archive on another drive than the folder, and a folder on a network or FUSE file system;
- a folder on FAT or exFAT, which keep a file's time too coarsely to tell that it changed, and on Windows a folder on anything but NTFS or ReFS, the two known to keep the journal ahead of the removals it covers across a power cut;
- a folder inside iCloud Drive, `~/Library/CloudStorage` or a folder OneDrive names, where removing a file can remove it from the cloud;
- files with other hard links, unless `--keep-hard-links`, which packs them and keeps them;
- anything, the folder itself included, with extended attributes (resource forks, Finder tags and comments, the mark of a downloaded file), access control lists, file flags (those `chattr` sets on Linux too), Windows attributes such as hidden or read-only, or alternate data streams, which a ZIP does not hold, unless `--drop-metadata`, which packs it without them and says, in `--check` and before the run, how many items lose each kind;
- files that take much less room on disk than they hold (sparse files, or ones the file system compresses), since they extract back in full, unless `--allow-sparse`;
- names in one folder that differ only in case where extraction would refuse them, symbolic links on Windows (extraction writes them back as text files there), and an archive that could pass 4 GiB on FAT;
- too little free space for the largest file.

Not kept for any file, and said by `--check` and before the run: creation and access times, the fraction of a second of a modification time, a link's own time and permissions, owners and groups, and setuid, setgid and sticky bits. The packed folder's own permissions and time come back with `--restore`, not with a later extraction, which makes the folder anew. `--keep-free` (2 GB unless given) is the space the run never uses.

What it cannot guarantee:

- On Linux and macOS, nothing keeps another program from writing to a file while it is packed. A change that alters the file's size or its times is noticed and the file kept. A change that alters neither is not, and a file renamed over a source in the instant between its last check and its removal is removed in its place.
- A flush is as good as the drive's own promise that the data is on it. The comparison reads the archive back through the system, which may answer from memory. Only process kills are tested, not power cuts.
- Sync folders are recognised by where they are: iCloud Drive, `~/Library/CloudStorage`, and the folders OneDrive names in its environment variables. Desktop and Documents kept in iCloud, and on Windows folders carrying the attributes of cloud files, are looked for too, but that could not be tried against a live sync client. Dropbox, Google Drive and others in a folder of their own are not recognised. Do not pack inside a synced folder.
- Snapshots (Time Machine, APFS, Volume Shadow Copy, btrfs, ZFS) keep removed files, and copies on the same drive can share their data, so space may not be freed. On APFS, btrfs and XFS the space check counts that, except what only a macOS snapshot holds: macOS normally deletes it by itself when space runs short, so the plan only names it. If that space comes back too late, for a snapshot made later, and on other file systems, the run stops when the next file does not fit, with everything packed so far kept.

[How it works](docs/how-it-works.md#removing-sources) has the journal, the order of every step and what the tests kill.

### Pack with a password

`--encrypt` protects every file in a ZIP with a password, with either mode, and in a 7z archive with `--keep-source`. The password is taken the way `extract` takes one: asked twice with hidden input on a terminal, or given with `--password-file`, `--password-stdin` or `--password`, any of which implies `--encrypt`. `HATCHZIP_PASSWORD` is read only with `--encrypt`, so a variable set for extraction never encrypts a pack by itself.

```sh
hatchzip pack old-site --keep-source --encrypt                         # asks for the password twice
hatchzip pack old-site --keep-source --password-file ~/.config/pass    # first line of a file
hatchzip pack old-site --keep-source --format 7z --encrypt             # 7z with encrypted names too
hatchzip pack old-site --remove-sources --encrypt                      # pack in place, encrypted
```

In a ZIP, each file becomes a WinZip AES-256 entry (AE-2), the encryption 7-Zip and WinZip write for ZIP. What it protects in a ZIP: the content of every file. As in any encrypted ZIP, the names of files and folders, link targets, sizes and times stay readable. Each file has its own random salt and its own key, derived from the password with PBKDF2-HMAC-SHA1, and an HMAC that a reader checks before it trusts the data. A password outside ASCII is encrypted as 7-Zip on the same system reads it: on Windows in the system's ANSI code page when every character has a form there, which is what 7-Zip 26 on Windows uses for every ZIP password, and as UTF-8 elsewhere, as 7-Zip on macOS and Linux reads it. Such a password may not open the archive in 7-Zip on another system; HatchZip tries both. A password in ASCII opens it everywhere.

In a 7z archive, every non-empty file's LZMA2 block and the index are encrypted with AES-256, so names, sizes, modes and times also need the password. Each block has a fresh random IV, the archive has one random salt, and the key is derived from the password's UTF-16LE bytes with SHA-256 and 2^19 rounds, the cycle power 7-Zip uses. `--remove-sources` remains ZIP-only. The password may be asked for in any of the ways above, and an empty password is refused before anything is written.

What opens a ZIP pack, as tested: `hatchzip extract`, 7-Zip 26.06 (`7zz x -p`, a password with an accented letter included) and bsdtar 3.7.4 (libarchive, `bsdtar -xf old-site.zip --passphrase ...`) give back the files byte for byte, and refuse a wrong password. On macOS 27, `unzip` (Info-ZIP 6.0) skips every file ("need PK compat. v5.1") and `ditto -x -k` stops with "Unknown compression type"; Archive Utility was not tried. WinZip and WinRAR were not tried. A 7z pack opens in `hatchzip extract` and 7-Zip 26.05 (`7zz t -p` and `7zz x -p`), and a wrong password is refused.

With `--remove-sources`, every entry of a batch is decrypted with the password, its authentication code checked and its bytes compared with the file before the file is removed. The password is never written anywhere but into the archive's entries, as the format puts it there: the journal only says the pack encrypts. So a resume, and `--restore`, ask for the password again, check it by decrypting the smallest file already packed, and refuse a password that does not decrypt it with status 5, before anything is cut, packed or removed. A pack stopped before it finished its first batch has no file to check a password against. Its resume asks for the password twice, as a new pack does. A password given another way (`--password-file`, `HATCHZIP_PASSWORD`) is used even if it is not the first one, and the output says that every file gets the password given now. `--restore` needs no password then. A pack that began without a password is not resumed with one. `--finish` needs no password, as it reads no file's data. In the desktop app, **Protect with a password** on the pack screen asks for the password and its confirmation, with **Show password**; continuing an encrypted pack or putting its files back asks for it again. If the pack stopped before its first batch was finished, the app does not continue it: put the files back, which needs no password then, and pack the folder again.

### Edit a ZIP

```sh
hatchzip edit game.zip --remove 'cache/**' --rename old.txt=notes.txt --dry-run
hatchzip edit game.zip --remove 'cache/**' --rename old.txt=notes.txt --add patch.bin=data/patch.bin
hatchzip edit game.zip --add readme.txt license.txt --yes
```

Leave room beside the original for the edited ZIP and the free space reserve (2 GB by default, adjustable with `--keep-free`). HatchZip checks the input, shows the changes and asks before writing. It verifies the new ZIP before replacing the original. Use `--dry-run` to preview or `--yes` to confirm in a script.

Use `/` between folders. A rename matches one exact entry. A removal matches a name or a folder and its contents, with `*` and `?` within a name and `**` across folders. Quote patterns to keep the shell from expanding them. Add regular files by path, optionally followed by `=` and a name in the ZIP. The default is the file's last path component.

For an encrypted ZIP, supply the password with `--password-file`, `--password-stdin`, `--password` or `HATCHZIP_PASSWORD`. New files in that ZIP use AES-256. Additions to an unencrypted ZIP stay unencrypted. After an interruption, run `hatchzip edit game.zip --cleanup` to remove the unfinished copy. Run `hatchzip list game.zip` before deciding which changes remain. See [ZIP editing](docs/zip-edit.md) for limits and verification.

### Convert an archive into a ZIP

`convert` re-packs any archive `extract` reads in place (7z, RAR, tar, compressed tar, ZIP, split sets) into a ZIP, on a disk without room for both. It extracts the archive in place into a work folder next to the ZIP, removing the archive as it goes, then packs that folder as `pack --remove-sources` does, removing each file once it is in the ZIP, flushed, read back and compared byte for byte. The disk needs the larger of what each half needs, never the archive, the files and the ZIP at once.

```sh
hatchzip convert game.7z --check            # what it would need; changes nothing
hatchzip convert game.7z                    # game.7z becomes game.zip next to it
hatchzip convert game.tar.gz --level 9 -o /data/game.zip
hatchzip convert secret.7z --encrypt        # an encrypted archive into a ZIP with a password
hatchzip convert game.7z --restore          # stop for good and get the files back
```

The result is always a ZIP (`--level 1` to `9`, or `--store`), on the archive's own drive, and an existing file is never written over. The work folder is `game.zip.hatchzip-converting`, and `game.zip.hatchzip-convert` records which half the conversion is in. After `Ctrl+C`, a crash or a full disk, run the same command again: it goes on with the half it was in, each from its own journal. `--restore` stops for good: the original archive cannot come back once extraction has begun, so restore leaves what `hatchzip extract` would have left, the files in a folder named after the archive (`game`), plus the archive with the entries not yet extracted, if any. Past the point where the archive can be given back (part of a 7z block or a `.tar.gz` stream already released), restore completes the extraction instead. Nothing is lost at any point.

A conversion goes on as it began: another `--level`, `--store`, `--encrypt`, `--no-encrypt` or `--name-encoding` on a later run is refused. The archive must match a checksum file next to it, as for `extract`; `--no-checksum-file` skips that. At a damaged entry the conversion stops, since the ZIP would lack part of the archive, and says how to get the other files.

An encrypted archive takes its password as `extract` does. Choose what the ZIP gets: `--encrypt` asks for a new password twice (or reads `--encrypt-password-file`), and `--no-encrypt` makes a ZIP anyone can open; one of the two is required. The ZIP's password is never read from `HATCHZIP_PASSWORD` or the archive's password options, and it is not stored: a later run, and `--restore` once files are in the ZIP, ask for it again or read `--encrypt-password-file`. Once a file is in the ZIP, a password that does not decrypt it is refused. Before that there is nothing to check a password against, so a later run asks twice, or uses what the file holds now, and says that every file gets the password given now. While they wait in the work folder, the extracted files are not encrypted. On Windows the archive's download mark goes on the ZIP, or with `--restore` on the files.

Refused before anything is touched: whatever `extract` refuses in place (such as a solid RAR), whatever `pack --remove-sources` would refuse for the folder (FAT and exFAT, network and FUSE file systems, synced folders, and on Windows anything but NTFS or ReFS), a ZIP on another drive, hard links (a ZIP cannot hold them), symbolic links on Windows, names a ZIP would not give back, and too little space. The terminal asks before removing the archive; `--yes` skips the question. The desktop and Android apps do not convert yet, and the result cannot be a 7z yet.

[How it works](docs/how-it-works.md#converting) has the order of the steps and what the tests kill.

### Machine-readable output (JSON)

The `list` and `check` commands support `--json` for scripts and other tools:

```sh
hatchzip list game.zip --json
hatchzip check game.zip --json
```

Both commands emit one JSON document on stdout, using the same top-level envelope. The following is an example of a successful `list --json` result. A `check --json` result uses `space_plan` instead of `entries`:

```json
{
  "version": 1,
  "archives": [
    {
      "archive_path": "game.zip",
      "state": "fresh",
      "format": "zip",
      "archive_size_bytes": 123456,
      "entry_count": 1,
      "remaining_uncompressed_size_bytes": 4096,
      "entries": [
        {
          "path": "readme.txt",
          "kind": "file",
          "size_bytes": 4096,
          "mode": null,
          "modified_at": null,
          "encrypted": false,
          "hard_link_target": null
        }
      ],
      "error": null
    }
  ]
}
```

`version` identifies the JSON schema. `archives` contains one result for each distinct archive, in input order. A split archive appears once, with `archive_path` naming its first volume.

The archive metadata fields are:

| Field | Meaning |
|---|---|
| `archive_path` | Archive path, or the first volume of a split archive |
| `state` | `fresh` or `resuming`; `null` when the archive could not be opened |
| `format` | Archive format, or `null` when unavailable |
| `archive_size_bytes` | Original archive size in bytes; `null` when resuming or unavailable |
| `entry_count` | Number of entries still to extract |
| `remaining_uncompressed_size_bytes` | Uncompressed size still to extract, in bytes |

The `format` field can be `zip`, `split-zip`, `7z`, `tar`, `tar.gz`, `tar.bz2`, `tar.xz`, `tar.zst`, `xz`, `zst`, `gz` or `bz2` (a single compressed file that is not a tar), `ar` (also for a `.deb`), `iso` (also for a UDF image), `rpm`, `dmg`, or `rar` when RAR support is enabled.

Fields that are unavailable are present as `null`, rather than omitted. For a resumed archive, `entry_count` and `remaining_uncompressed_size_bytes` describe only the entries and data still to extract. The original archive size is not reported because parts may already have been removed.

`list --json` adds an `entries` array. Each entry has:

| Field | Meaning |
|---|---|
| `path` | Safe archive member path, using `/` separators |
| `kind` | `file`, `directory`, `symlink` or `hard_link` |
| `size_bytes` | The size recorded by HatchZip's archive model, in bytes |
| `mode` | The mode as the archive stores it, as an integer, or `null` when unavailable. ZIP usually includes the file-type bits (`33188` for a plain file); tar usually stores only the permission bits (`420`) |
| `modified_at` | Modification time in RFC 3339 UTC, or `null` |
| `encrypted` | Whether the entry is encrypted |
| `hard_link_target` | Target path for a hard link, otherwise `null` |

With `list --nested --json`, `path` is a display chain separated by `!/`. Treat it as a label, never as an output path. A streamed ZIP entry whose type cannot be determined has `kind` set to `unknown`. Each entry also has a `depth` (zero for an entry in the outer archive) and, when inspection failed or hit a limit, a `nested_skip` string explaining why. Archive metadata still describes the outer archive.

Paths containing invalid UTF-8 are represented using U+FFFD, the Unicode replacement character, matching the paths HatchZip extracts.

`size_bytes` reports the archive model's value without estimating or recalculating it. Its meaning can depend on the format and entry type. TAR and RAR directory entries have a size of zero. TAR and RAR symbolic links use the byte length of their target path. TAR hard links use the target file's size when it can be found, otherwise zero. RAR 5 hard links and file copies use the target file's size. ZIP and 7z report the size supplied by their respective archive readers.

`check --json` adds a `space_plan` object:

| Field | Meaning |
|---|---|
| `fit` | The same preview object as the `planned` event in [extraction progress](docs/embedding.md#planned) |
| `needed_bytes` | Space required by the selected extraction mode, or by keeping the archive if in-place extraction is refused |
| `in_place_needed_bytes` | Space required to extract while removing the archive, or `null` when that mode cannot be selected |
| `archive_kept_needed_bytes` | Space required to extract while keeping the archive, or `null` when that mode cannot be selected |
| `archive_shared_bytes` | Bytes of the archive that a copy or a snapshot shares, which removing the archive does not free. `in_place_needed_bytes` counts them, except where only a macOS snapshot holds them, which macOS normally deletes by itself when space runs short. `0` when nothing shares them, when the system does not tell, or when the destination is on another drive |
| `available_bytes` | Usable available space |
| `reserved_bytes` | Space reserved by `--keep-free` |
| `fits_in_place` | Whether extraction fits while removing the archive |
| `fits_with_archive_kept` | Whether extraction fits while keeping the archive |
| `in_place_refusal_reason` | Why in-place extraction is unavailable, or `null` |

The `fit` object reports `output_bytes` (including any output already committed), `available_bytes`, `available_after_bytes` (free space after extraction, or `null` if it does not fit), `freed_bytes` on the destination drive, `reserved_bytes`, `peak_bytes` excluding the reserve, `shortfall_bytes` including the reserve, and `in_place_refusal_reason` or `null`. Its `verdict` is `fits_in_place`, `fits_with_copy` (the archive is kept) or `does_not_fit`. The shortfall is zero when the run fits.

The needed amounts are the peak of free space a run uses, without `reserved_bytes`: a mode fits when `available_bytes` is at least its needed amount plus `reserved_bytes`. A fit field is `null` when that extraction mode cannot be selected. For example, a resumed extraction must continue in the mode recorded in its journal, so the alternative mode is `null`. An orphaned archive has no remaining space plan and reports `space_plan: null`.

When in-place extraction is refused, `check --json` exits with code `1`, sets `in_place_refusal_reason`, and leaves the archive result's `error` field as `null`. The archive can still be extracted with `--keep-archive` when that mode is supported.

For a partially extracted archive, `check --json` has a `damaged_entries` list: the entries an earlier run went past with `--skip-damaged`, empty when there are none. It is `null` for an archive nothing was extracted from and for one that could not be read. Each object has `path`, `size_bytes`, `saved_bytes`, `saved_path` (the path plus `.damaged`, relative to the output folder, or `null` when nothing was saved) and `reason`: `checksum` (every byte decoded, the checksum does not match), `decode` (decoding stopped partway) or `after_damage` (it follows data that could not be decoded in the same solid block), and `reread_from_byte`: 0 when the whole entry was decoded a second time, otherwise the byte of the entry from which it was, for an entry whose archive bytes before that were already freed, and `parts`: for a split set, the file names of the parts its data lay in, one when the damage is pinned to that part and several when the data reached across them, which then cannot be told apart, and empty for an archive in one file.

`check --json` also has a `solid_blocks` list, with one object for every 7z solid block of 512 MiB of output or more, in archive order. It is empty for every other archive. It is `null` whenever `space_plan` is `null`, and with `--keep-archive` (or when resuming a run that keeps the archive), where the blocks are not searched: a kept archive is never released, so the list has no bearing on it. It describes the archive only: whether a block is streamed is decided by the extraction, from a full search of the block, whatever the list says.

Searching a block means reading its packed data from the start, so `check` spends at most one second per archive on it. A block it could not finish in that time is reported as searched in part: `restart_points_complete` is `false`, and `restart_points` counts only the part that was searched. Whether the search finishes depends on the block's size and on how fast the disk reads it, so the same archive can give a complete answer on one run and a partial one on another.

| Field | Meaning |
|---|---|
| `packed_size_bytes` | The block's size in the archive |
| `uncompressed_size_bytes` | The size of the files the block holds |
| `method` | The block's compression methods, such as `LZMA2` or `BCJ_X86 LZMA2` |
| `restart_points` | Places inside the block where decoding could begin with nothing saved: LZMA2 chunks that reset the dictionary. `null` when the block was not searched. When `restart_points_complete` is `true`, all the block has (`0` when it has none). When it is `false`, the ones in the part that was searched: the block has at least that many |
| `restart_points_complete` | `true` when the search reached the block's end, `false` when it stopped at the time limit, `null` when the block was not searched |
| `searched_uncompressed_size_bytes` | How much of the block's output the search covered, counted from the block's start: `uncompressed_size_bytes` when the search is complete, less (down to `0`) when it is not, `null` when the block was not searched |
| `max_restart_spacing_bytes` | The most output between two neighbouring restart points, counting the block's start and end. A point inside a link's target is counted here, though the extraction passes over it, so the gap a run meets there can be a little wider. `null` when there are no restart points, and whenever `restart_points_complete` is not `true`: the widest gap may lie in the part that was not searched |
| `max_restart_spacing_estimated` | `true` when `max_restart_spacing_bytes` is an upper bound worked out from the archive's header rather than measured: a BCJ2 block, whose restart points lie in its MAIN stream, so how much output lies between two of them takes decoding to know. `false` otherwise, `null` when `max_restart_spacing_bytes` is |
| `no_restart_points_reason` | `null` when restart points were found. Otherwise `no_dictionary_resets` (LZMA2 written in one piece), `lzma`, `filter`, `bcj2`, `encrypted`, `other_method`, `invalid_chunks`, `too_many_chunks`, `read_error` or `time_limit` (the search stopped at the time limit before it found one, which does not mean the block has none); see the [format notes](docs/formats.md#7z-solid-blocks) |

Each archive result has an `error` field containing an error message or `null`. If one archive in a multi-archive command cannot be read, the other results are still emitted. The command continues through the inputs and exits with the status of the first archive that did not succeed.

JSON output is written only to stdout. Progress messages and errors are written to stderr. Existing exit codes are preserved, including exit code `3` for insufficient disk space.

`cleanup --json` reports, in the same envelope, one object for every archive it looked at:

| Field | Meaning |
|---|---|
| `archive_path` | The archive, or the first volume of a split set |
| `format` | Its format, or `null` when it was not opened |
| `archive_size_bytes` | The size of every volume together |
| `entry_count` | How many entries it holds, or `null` when it was not opened |
| `status` | `identical`, `mac_metadata` (identical but for `._` files that are not on disk), `different`, `not_extracted` or `skipped` |
| `removable` | `true` when the contents of every file and link in it were compared with files that stay, and nothing else was found in it but times, permissions, owners, access control lists and comments. [What is not noticed](docs/how-it-works.md#finding-archives-that-are-already-extracted) |
| `kept_for` | For an `identical` archive that is not `removable`, the archive that counts instead, because one of the two is among the files the other was compared with. Otherwise `null` |
| `extracted_to` | The folder it was compared with, or `null` |
| `contents_compared` | `false` when names and sizes already ruled the folder out, so the counts below go by those |
| `entries_matched` | Entries that match what is at their path |
| `entries_different` | Entries whose file differs |
| `entries_missing` | Entries that are not there |
| `mac_metadata_entries` | `._` entries of Mac metadata that are not on disk as files |
| `reason` | Why a `skipped` archive was: `placeholder`, `in_progress`, `recent`, `link`, `hard_linked`, `encrypted`, `wrong_password`, `damaged`, `unlisted` (it holds bytes that are none of its files, or its format can't say), `attributes` (extended attributes, or records HatchZip doesn't know, in a tar's headers), `same_name`, `empty`, `changed` or `unreadable`. Otherwise `null` |
| `message` | The same in words, or `null` |

`extract --progress-json` reports an extraction as it runs, one JSON object per line: the plan, the checks, the bytes extracted and the archive bytes freed, and how each archive ended. [docs/embedding.md](docs/embedding.md) documents it field by field, with how a launcher or installer should bundle and run HatchZip.

### Support line

After an extraction that frees 5 GB or more, the command line may print one line on standard error, such as `HatchZip saved you 38.2 GB. Support it: https://hatchzip.dev/sponsor.html`, at most once every 30 days (the desktop app shares the count). It is printed only when standard error is a terminal, and never with `--quiet`, when `CI` is set, or when `HATCHZIP_NO_SUPPORT=1` is set. Standard output and JSON output never contain it.

### Note before the first extraction

Before the first extraction that removes its archive, the command line prints two lines on standard error saying what happens if the computer stops halfway: run the same command again to continue, or `hatchzip restore` to turn what is left back into an archive. Restore does that in most cases; when it can't, partway through a compressed tar, a 7z solid block or a large file, it says so before changing anything, and the extraction has to be finished. The note is printed once ever, recorded in the same state folder once the run it came before has started (a run turned down at the question shows it again), under the same conditions as the support line (a terminal, no `--quiet`, no `CI`). The desktop app shows the same three points once, before its first such extraction, with "Don't show this again".

### Exit status

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | Failure. If extraction had started, progress is saved. This includes a disk that fills during an extraction and a damaged entry found during one. |
| 2 | Invalid command line |
| 3 | Not enough free space. This run changed nothing; a resumed extraction keeps its saved progress. The exception is `pack --remove-sources` when the disk fills during the run: the batches before that are packed and their files removed from the folder. That progress is saved, and the same command goes on once space is free. `extract -` keeps the files it wrote before the one that did not fit. |
| 4 | The archive is damaged, found by `check`, `test` or the checks before an extraction starts. Nothing was deleted. `extract -` also exits 4 when the stream ends early or does not decode, keeping the files before that point. |
| 5 | The archive is password protected and no correct password was given. For `pack`, going on with or restoring a pack that encrypts, without the password it began with. |
| 6 | The extraction completed, but with `--skip-damaged` it went past damaged entries, which are listed, on screen and in `hatchzip-damaged-entries.txt` in the output folder, and were not extracted whole. With `--salvage`: entries were skipped, listed the same way, or the archive ends before its index. |
| 130 | Paused with Ctrl+C. Run the same command to continue. `cleanup` starts over. |

With several archives, the status is that of the first archive that did not succeed.

### Using HatchZip from AI agents

[skills/hatchzip/SKILL.md](skills/hatchzip/SKILL.md) is an agent skill for Claude Code and other agents that read the Agent Skills format. It tells an agent to reach for HatchZip when an archive won't fit, to run `hatchzip check --json` first, to keep the archive when there is room, and to ask you before extracting in place, since that removes the archive. To install it in Claude Code, as a plugin that updates with HatchZip:

```
/plugin install hatchzip --marketplace xevrion/hatchzip
```

On Claude Code before 2.1.275, run `/plugin marketplace add xevrion/hatchzip`, then `/plugin install hatchzip@hatchzip`. To copy the skill by hand instead, or for another agent that reads skills from a folder:

```sh
mkdir -p ~/.claude/skills/hatchzip
curl -fsSL https://raw.githubusercontent.com/xevrion/hatchzip/main/skills/hatchzip/SKILL.md -o ~/.claude/skills/hatchzip/SKILL.md
```

The skill only tells the agent how to use HatchZip; the agent still needs the `hatchzip` command (see [Installation](#installation)) and asks for it if it's missing.

## Is HatchZip safe

HatchZip destroys the archive as it extracts, so it is built around never losing a file that has not safely landed on disk.

- **Nothing changes until the plan fits.** The space check runs before the first byte is touched, and it replays the whole extraction to find the moment that needs the most free space, not just the total.
- **A file is written, flushed to the physical disk and renamed into place before the part of the archive holding it is cut off.** A crash at any point leaves either the file or its bytes in the archive, never neither.
- **A file is read back before its bytes are cut.** After the flush, each file is opened again by its path and compared with what was written. A file that antivirus software blocked or quarantined, that another program removed or changed, or that does not read back as written stops the run before anything more is cut, and the message says what the archive still holds. For a file extracted whole that is all of it, and running the same command again extracts it again. A large file that frees its archive bytes while it is written keeps only what was written since its last resume point in the archive, so the file on disk has to be in place for the next run to go on. If antivirus software took or blocked a file and you trust the archive, allow the file or exclude the output folder in your antivirus software, then run the same command again. If you do not, `hatchzip restore` makes what is left a normal archive again in most cases. When it can't, partway through a compressed tar, a 7z solid block or a large file, it says so before changing anything, and the extraction has to be finished. This catches a file removed or changed before its bytes are cut, not one removed afterwards.
- **Damage stops the run where it is.** Every file's CRC-32 is checked as it is extracted. A damaged file is not written, and it stays in the archive along with everything before it. Going past it takes `--skip-damaged`, which is never applied unasked, and even then a damaged file is never written under its own name (see [Damaged entries](#damaged-entries)).
- **A SHA-256 you give is checked first.** With `--sha256 <hex>`, the archive is read once in full, with a progress bar, and the run stops with nothing modified if the hash differs, which usually means a partial or different download.
- **A checksum file next to the archive is checked first.** Without `--sha256`, when `<archive>.sha256`, `<archive>.sha512`, `SHA256SUMS`, `sha256sums.txt`, `SHA512SUMS` or `sha512sums.txt` in the archive's folder lists the archive by name, the archive is read once and compared with it before anything changes, and a mismatch stops the run with nothing modified. The file is only ever a reason to stop: a match skips no other check, and it says nothing about who made the archive, since anyone who can replace the archive can replace the file next to it. Not asked for an extraction that is resumed, including the resume `--wait-for-space` starts once space is free, nor by `--salvage`, which only reads an archive known to be incomplete. `--no-checksum-file` skips it. MD5 and SHA-1 files are not read.
- **An `.sfv` file is checked first.** When one named after the archive is next to it, as split downloads often have, every volume is checked against it before anything changes. A damaged or missing volume stops the extraction with nothing modified.
- **Hostile archives are refused before anything is deleted:** paths that escape the output folder, entries that overlap each other, entries that appear twice, names that differ only in case on a destination not known to keep them apart, and links where other entries need a folder. Setuid and setgid bits are never restored, and symlinks are created only after every regular file is written, so nothing can be written through one. Progress files found next to an archive are checked the same way: they may only name that archive's own volumes and links inside the output folder.
- **A hard-linked archive is left alone.** Shrinking a file shrinks it under every name it has, so an archive or volume with another hard link is refused in place before anything changes. `--keep-archive` still extracts it.
- **A kept archive stays as it was.** With `--keep-archive`, the code that shrinks, frees or deletes archive bytes refuses to run for the whole extraction, and its progress file has a format older versions refuse, so none of them can resume it in place.
- **A replaced file is never deleted early.** With `--replace`, existing files are moved aside, and the moves flushed to disk, before the first file is extracted, and they are deleted only when the extraction completes. The progress file records the move in a format older versions refuse, since they would not put the files back.

What it cannot protect against: if the download itself is damaged, the files before the damaged spot are extracted and the archive is partly gone. Use `--verify-first` when the archive can't be downloaded again and has no `.sfv` file. A run that stopped at damage can be turned back into an archive with `restore` (unless it stopped inside a large entry whose archive bytes were already being freed), or taken past the damage with `--skip-damaged`, which saves what decodes of the damaged files and then removes their data from the archive with the rest. On btrfs, XFS or APFS, space that a snapshot or a copy sharing the archive's data holds is not freed until that is deleted too. The space check counts it and says so. A snapshot on macOS is not counted, only named, since macOS normally deletes it by itself when space runs short.

### Antivirus warnings

HatchZip does not connect to the network to extract, pack or restore. The engine, the `hatchzip` command and the desktop app have no networking code and no networking library, and CI fails if an HTTP, TLS or socket crate enters their dependency tree ([deny.toml](deny.toml)). The one exception is opt-in: with **Check for updates automatically** on, a separate program, `hatchzip-updater`, fetches one signed file from GitHub once a day, and the installer when you click **Update now**. Both are plain HTTPS requests with no ID, no cookie and no query string. HatchZip collects nothing and sends nothing about you.

The Windows release files are not code-signed yet, and some antivirus engines that score files by machine learning or behaviour flag new, unsigned programs. From 0.1.12 the macOS downloads are signed with a Developer ID and notarized by Apple. On VirusTotal, the v0.1.3 Windows setup is flagged by 4 of 70 engines, all heuristic or machine-learning scores; Microsoft Defender reports it clean. What sandboxes list is what any installer does: it writes program files, adds the right-click menu and "Open with" entries, and runs Inno Setup's helper process. Windows code signing is planned through the [SignPath Foundation](https://hatchzip.dev/code-signing.html).

To check that a download is genuine, compare its SHA-256 with the `.sha256` file next to it, or verify that this repository's release workflow built it:

```sh
gh attestation verify HatchZip-x64-setup.exe --repo xevrion/hatchzip
```

[Verify your download](https://hatchzip.dev/verify.html) has the commands for every system and the checksum of every release file, each with its VirusTotal report. Or build it yourself: `cargo install hatchzip`.

## Supported formats

| Format | Status | Freed in steps of |
|---|---|---|
| ZIP, ZIP64, self-extracting `.exe` ZIPs | Supported. Tested: Stored, Deflate, Deflate64, bzip2, LZMA, PPMd, XZ and Zstandard, including archives made by 7-Zip itself, and entries past the 4 GiB mark. Names not marked as UTF-8 are read in the code page they were written in; see [File names](#file-names-from-japanese-chinese-korean-and-russian-systems). | One file |
| 7z, solid and non-solid | Supported. Tested with archives made by 7-Zip 25.01: LZMA2 (its default), LZMA, BCJ with LZMA2, bzip2, Deflate and PPMd; Zstandard with an archive made by py7zr, since 7-Zip has no Zstandard coder for the 7z format; and LZ4 and Brotli with archives made by 7-Zip ZS 25.01, the 7-Zip build that adds those coders. A coder this build has no decoder for is refused before anything is touched. | One solid block |
| tar (uncompressed) | Supported, including long names, symlinks and hard links. A tar with another tar joined behind it is refused in place; `--keep-archive` extracts the first | One file |
| `.tar.gz`, `.tgz` | Supported, including multi-member gzip (`bgzip`, `pigz -i`) and split `.tar.gz.001` sets. Extracted from the front, freeing the compressed bytes behind the decoder where the filesystem can punch holes; every gzip CRC-32 and length is checked before anything is touched. Tested with archives from GNU tar with gzip, and pigz. Elsewhere (FAT32, exFAT) it still extracts and resumes, but needs room for the archive and every file at once, and `check` says so. | 256 MiB of output |
| `.tar.bz2`, `.tbz2`, `.tbz` | Supported, including concatenated bzip2 streams and split `.tar.bz2.001` sets. Extracted from the front, freeing bytes at CRC-checked block boundaries where hole punching is available. Every block and combined stream CRC is checked before anything is touched. Damage is refused before extraction. On FAT32 and exFAT it needs room for the archive and every file at once. | 256 MiB of output |
| `.tar.xz`, `.txz` | Supported when the xz stream holds more than one block, which is xz's multithreaded default and what `xz -T4 -6 --block-size=8MiB` writes. Each block is decoded on its own and its CRC-32, CRC-64 or SHA-256 checked; an LZMA2 dictionary is not carried between blocks, so a point needs no window. A one-block archive (`xz -T1`, and xz before 5.4) is freed from inside its block, with the decoder's state saved in a file next to the archive at each point; it is refused in place, and extracts with `--keep-archive`, when the block has a BCJ or Delta filter, a SHA-256 check or a dictionary over 64 MiB (16 MiB in 32-bit builds), and in builds from crates.io (see [With Cargo](#with-cargo)). Refused before anything is touched: unknown checks, unknown filters, concatenated xz streams, and dictionaries over 1 GiB. A stream with no checks (`--check=none`) is refused in place, since damage inside it could not be caught before the bytes are freed, and extracts with `--keep-archive`. | 256 MiB of output |
| `.tar.zst`, `.tzst` | Supported when the zstd stream holds more than one frame, as `pzstd` and concatenated files write. Each frame is independent and decoded on its own, with its XXH64 checksum verified before the frame behind it is freed, so a point needs no window. Skippable frames are skipped, including the one `pzstd` writes before every frame and the seekable format's table. The `zstd` CLI writes one frame even with `-T0`; such a file is freed from inside its frame, with the decoder's state saved in a file next to the archive at each point, and `check` gives an estimate of the space it needs. It is refused in place, and extracts with `--keep-archive`, when its window is over 64 MiB (`--long=27`; 16 MiB in 32-bit builds), and in builds from crates.io. Refused before anything is touched: frames that name a dictionary, and windows over 1 GiB (`--long=31`). A stream whose frames carry no checksum is refused in place, since damage inside it could not be caught before the bytes are freed, and extracts with `--keep-archive`. On FAT32 and exFAT it needs room for the archive and every file at once. | 256 MiB of output |
| A single `.xz`, `.zst`, `.gz` or `.bz2` file that is not a tar (`game.img.xz`, `disk.iso.zst`, `dump.sql.gz`) | Supported under the same rules as the compressed tars: extracted from the front to one file named after the archive without `.xz`, `.zst`, `.zstd`, `.gz` or `.bz2` (`game.img`), freeing the blocks, frames or members behind the decoder. Gzip and bzip2 never record the exact length (a gzip member's ISIZE wraps at 4 GiB), so those are always decoded once more before extraction to count it. Its size comes from the xz index, or from the zstd frame headers; when a frame header leaves it out, as `pzstd` and a `zstd` reading a pipe do, the stream is decoded once more before extraction to count it. A one-block or one-frame file, which is what `xz -T1` and the `zstd` CLI write, is freed from inside with the same limits as a `.tar.xz` or `.tar.zst`. A file without checks is refused in place and extracts with `--keep-archive`. Without `-o`, the file is written next to the archive, as `xz -d` writes it; a file already there with that name is refused unless `--replace`, `--skip-existing` or `--keep-both` says what to do, as for any entry. In the desktop app, "Always in a folder" puts it straight into that folder. | 256 MiB of output |
| Split archives (`.001`, `.002`, ...) of any format above, as 7-Zip makes them | Supported | One file or block; each volume is deleted once emptied |
| Password-protected ZIP (ZipCrypto and AES) and 7z (AES, including encrypted file lists) | Supported. HatchZip asks for the password, once for several archives that share it, or takes `--password`, `--password-file`, `--password-stdin` or `HATCHZIP_PASSWORD` (see [Passwords](#passwords)), and proves it on one file before anything is deleted. It is never saved, so a resumed run asks again, unless it is in the [saved passwords](#saved-passwords) in the system's password store. | Same as unencrypted |
| One huge solid 7z block | An LZMA2 block of 512 MiB of output or more with restart points (7-Zip's default on 4 or more threads), alone or behind one BCJ or Delta filter, frees its space while it is extracted, on a disk that can punch holes. So does a BCJ2 block, which 7-Zip's Ultra level writes for executables, except for its three smaller side streams, which are freed with the block. Otherwise it needs free space for the whole block, as the table above shows. `check` says which. | |
| RAR, RAR 5 and RAR 4, single files and volume sets (`.part1.rar`, `.part2.rar`, ... or `.rar`, `.r00`, ...) | Supported in the release builds, decoded by UnRAR (see [License](#license)); builds without the `rar` feature, such as `cargo install hatchzip`, refuse RAR before anything is touched. Password-protected files work as for ZIP: a RAR 5 password is proven by its check value, a RAR 4 one by decoding the smallest encrypted file, which for a large file can take a while. Archives with encrypted file names ("Encrypt file names", `rar -hp`) need the password even to be listed, and are freed file by file like any other. A large stored file is freed while it is written, as in tar. The desktop app can locate missing volumes in other folders or on other drives. It can keep the volumes or extract in place when the archive and filesystems support it. Symbolic links (RAR 5 Unix and Windows links, RAR 4 Unix links) are made at the end like tar's. RAR 5 hard links and file copies must point to an earlier regular file in the archive. Hard links share the target’s permissions and modification time. File copies keep their own. Drives without hard links get a copy instead. On Unix, targets must give their owner read permission. Refused before anything is touched: junctions, Windows links to absolute paths, an encrypted or split RAR 4 link, links whose target cannot be made on this system, dictionaries over 4 GB, a volume that cannot be found, or a stray volume after the last. If a RAR 5 link or copy has already been cut but its target is still in the archive, resume extraction before using `restore`. For archives with encrypted file names, `restore` needs the password and writes the new end header encrypted like the archive's other headers. Tested with archives made by RAR 6.24 (RAR 5 and RAR 4) and archives written by the test suite; sets made by WinRAR 7.23 were tested on Windows when RAR support was first written. | One file; a volume once every file that reaches into it is out |
| Solid RAR | Extracted only while the archive is kept (`--keep-archive`): a solid archive decodes front to back in one pass and HatchZip doesn't save UnRAR's state yet, so it can't be freed as it goes or resumed mid-way. In place, it is refused before anything is touched. | |
| Native split ZIP (`.z01`, `.z02`, ..., `.zip`), as Info-ZIP `zip -s`, WinZip and WinRAR write it | Supported. HatchZip reads the index in the last part itself, maps every offset in it to its part, and hands the zip library the same index for the joined parts, so decoding, CRC checks, passwords (ZipCrypto and AES) and freeing space inside a large file work as for any ZIP. Any part's name opens the set, `.zip` included. Refused before anything is touched: a part missing, a stray part after the last, the last part on its own, an empty part, an index that points outside its parts, and a part whose entries disagree with the index, such as one from another copy of the archive. `restore` works; once the `.zip` is gone, it writes a new `.zip` holding only the index. Sets on removable media whose parts all have the same name are not handled. The test suite builds sets itself and, where Info-ZIP is installed, with `zip -s`; sets from WinZip and WinRAR are not tested. | One file; a part once every file that reaches into it is out |
| ar archives and `.deb` packages, GNU and BSD | Supported. Every member is stored, so a `.deb` comes out as `debian-binary`, `control.tar.*` and `data.tar.*`, which HatchZip can then extract in turn. Tested with packages from `dpkg-deb` 1.22.6 and archives from `bsdtar` 3.8.11 in both formats | One member |
| Disc images (`.iso`): ISO 9660 with Rock Ridge and Joliet names, and UDF (physical, sparable and metadata partitions) | Supported. Names come from the UDF tree when there is one, then Rock Ridge, then Joliet. When an image has both UDF and Rock Ridge, as `mkisofs -udf -R` writes it, symbolic links and permissions come from Rock Ridge. Images whose files share or interleave their data, or start before the end of the folders, or that hold files only another of their directory trees lists, extract with `--keep-archive`. UDF virtual partitions (CD-R written a session at a time) are refused. Tested with images from `xorriso` 1.5.8 and with UDF images written by a test script and checked with 7-Zip | One file |
| UDIF disk images (`.dmg`) with HFS+ or APFS volumes | List and extract unencrypted images with raw, zlib, bzip2, LZFSE or LZMA chunks. Use `--keep-archive` to extract without mounting the image. | The whole image |
| RPM packages (`.rpm`), with a gzip, bzip2, xz, zstd or LZMA payload | Extracted only while the archive is kept (`--keep-archive`): the files are one cpio archive in one compressed stream, which can't be freed from its end. Payloads with a file over 4 GiB (`07070X`) are refused. Tested with packages assembled by a test script and compared with `bsdtar` | The whole package |

## How it works

ZIP, 7z and tar all store their contents as a sequence of independent pieces: files for ZIP and tar, solid blocks for 7z. ZIP and 7z keep their index at the very end. HatchZip saves that index to a side file, then extracts pieces starting from the last one in the archive. After each batch it truncates the archive to where that batch began, which every operating system and filesystem supports; for a split archive, that means deleting whole volumes and shortening one. RAR stores files one after another like tar, so it is freed file by file too, and a volume is deleted once every file reaching into it is out. A `.tar.gz`, `.tar.bz2`, `.tar.xz` or `.tar.zst`, or a single `.xz` or `.zst` file, is one compressed stream that can only be decoded from the front, so HatchZip extracts it front to back and punches holes in the compressed bytes it has used, at resume points it can restart from after a crash. The full design, including the exact order of writes that makes a crash safe, is in [How it works](docs/how-it-works.md).

## How it is built

HatchZip is written with the help of AI coding assistants, and [AGENTS.md](AGENTS.md) is the rulebook they work under. It is the strict part of the project: the tool deletes its own input, so a change only lands with proof.

- **More than 130 tests run on Linux, macOS and Windows** for every change, in CI on real machines of each kind.
- **Crash tests kill the process at every step** where it writes a file, saves its progress or cuts the archive, then resume and compare every extracted file byte for byte.
- **Freeing space is checked, not assumed.** CI fails if ext4, APFS or NTFS do not really give the space back.
- **Damaged and hostile archives are part of the suite:** paths that escape the folder, overlapping entries, bad CRCs, truncated downloads, wrong passwords.
- **Every number in this README was measured** on real hardware, and the conditions are written next to it.

Pull requests and bug reports from people are held to the same rules, and are very welcome.

## Star history

<a href="https://star-history.com/#xevrion/hatchzip&Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=xevrion/hatchzip&type=Date&theme=dark" />
    <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/svg?repos=xevrion/hatchzip&type=Date" />
    <img alt="Star history of xevrion/hatchzip" src="https://api.star-history.com/svg?repos=xevrion/hatchzip&type=Date" />
  </picture>
</a>

## Sponsor HatchZip

HatchZip is free and open source, and it stays that way: no paywall, no ads and no sponsor logos in the app. The one request inside it is a single thank-you line after an extraction that frees 5 GB or more, shown at most once every 30 days, with a link to the sponsor page. It makes no network call, and it can be turned off in Settings or, on the command line, with `HATCHZIP_NO_SUPPORT=1`; the command line prints it only to a terminal, never with `--quiet`, in CI or into a pipe. Sponsorship pays for part-time maintenance (reviews, releases and support), an independent security review of the code that frees archive space, and new formats such as single-frame `.tar.zst`.

Sponsor through [GitHub Sponsors](https://github.com/sponsors/xevrion), or see [hatchzip.dev/sponsor.html](https://hatchzip.dev/sponsor.html) for every option, including company sponsorship. [SPONSORS.md](SPONSORS.md) has the sponsor policy and the list of sponsors.

## License

HatchZip is licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.

RAR archives are decoded by the UnRAR source code, which is freeware under its own [license](LICENSE-UNRAR): free to use for extracting RAR archives, but not to build a RAR compatible archiver. It is compiled in only with the `rar` cargo feature, which is off by default, so `cargo install hatchzip`, the crates on crates.io and distribution builds are open source throughout and need no C++ compiler. The release builds on the [releases page](https://github.com/xevrion/hatchzip/releases) have it on, and every release download includes `LICENSE-UNRAR`.

## Contributing

Bug reports, especially from filesystems and operating systems not covered by CI, are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) first.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in HatchZip by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
