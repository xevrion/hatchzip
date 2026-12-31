# TODO

Ticked when it is merged and tested, not when it is started.

## Launch: before announcing anywhere

- [x] ZIP, 7z, tar and split archive extraction, freeing space as it goes
- [x] Crash-safe resume, tested by killing the process at every commit point
- [x] Space check before touching anything, with a kept-free margin
- [x] CLI: help with examples, shell completions, man page, exit codes, `--quiet`, `list`, `test`
- [x] MIT OR Apache-2.0, repository public
- [x] CI green on Linux, macOS and Windows (the full suite, crash tests included, on real Windows and macOS runners)
- [x] Ctrl+C message tells the truth: it stops mid-file and redoes that batch on resume
- [x] Extract into a folder that already has other files ("Extract here"), never overwriting one
- [x] `hatchzip restore`: turn a half-extracted archive back into a normal ZIP, 7z or tar any tool can open (tested with `unzip`, `7z` and GNU `tar`, including interrupted restores)
- [ ] Decide whether `--verify-first` becomes the default
- [x] Release workflow: static binaries for Windows x64, macOS arm64 and x64, Linux x64 and arm64, smoke tested, with SHA-256 checksums (dry run passed on all five)
- [x] First release: v0.1.0 on GitHub Releases, 11 downloads with checksums; the one-line installer tested against it
- [x] One-line install: `install.sh` for Linux and macOS (tested locally, including a tampered checksum and uninstall), `install.ps1` for Windows
- [x] Test `install.ps1` on a real Windows machine against a published release (Windows 11 with PowerShell 5.1 and 7.7, against 0.1.14: install, update, a pinned older version, an unknown version, another `hz` on PATH, uninstall; #248 came out of it)
- [x] Archive over 4 GB with 64-bit offsets, including a crash and resume past 4 GiB (sparse test archive)
- [ ] Real run on a big real-world archive and on a real Windows machine
- [ ] Demo GIF at the top of the README: `unzip` fails on a nearly full disk, HatchZip finishes
- [x] Publish to crates.io so `cargo install hatchzip` works (`hatchzip` and `hatchzip-core` 0.1.0; installed from crates.io in a clean folder)
- [ ] Open a handful of `good first issue` issues from the lists below

## Requested after launch

- [ ] `watch --in-place` needs a reliable completion signal before it can safely remove downloads.
- [x] `.tar.gz`, for datasets
- [x] `.tar.zst` and `.tar.xz` (see Formats)
- [x] RAR, single files and volume sets (`.part1.rar`, `.rar` with `.r00`, ...): freed file by file, volumes deleted as they empty, a big stored file freed while it is written; solid RAR only with `--keep-archive`; behind the `rar` cargo feature, on in the release builds; encrypted file names (`-hp`) with the password, but no `restore` for them; no links; see Formats
- [x] Native split ZIP (`.z01`, ...) (see Formats)
- [x] Check the volumes against an `.sfv` file next to the archive before starting, and stop if one doesn't match
- [x] Extract several archives one after another from one command or one right-click, checking the space for each: `extract`, `check`, `test` and `list` take several archives, `extract` stops at the first that does not complete with a summary and its exit code; the right-click task window queues several, in one window on every system: Dolphin, GNOME Files, Nemo and Finder hand over the whole selection, and Explorer's one process per file hands its archive to the first one's window
- [ ] A separate helper to watch a folder, wait for downloads to finish, run `hatchzip extract` and save a receipt for each run (keep the archive by default)
- [x] Android app (the JNI bridge in `crates/android` and the Compose app in `android/app`): extract in place through the system file picker, RAR, and a queue of several archives; the first public test build has not shipped yet (see [docs/android.md](docs/android.md))
- [ ] Android: publish device compatibility results with the model, Android version, storage location and what worked
- [ ] Compress one huge file in place when there is no room for a copy. Free its start with hole punching as it is compressed, with resume points like extraction has. Folder packing is available in the desktop app and on the command line. `hatchzip pack --keep-source` writes a new ZIP with HatchZip's own writer, stored or deflate, ZIP64 where needed; `--format 7z` and `--format zst`, and packing several items of one folder, are available on the command line too. `hatchzip pack --remove-sources` removes each file once it is compared with the archive and journaled. An interrupted pack can resume or put the files back (`pack --restore`). A debug-only lab frees a single file's start as it packs it to zstd ([docs/design/single-file-zstd-lab.md](docs/design/single-file-zstd-lab.md)); it is not ready for release
- [x] Keep the archive when there is room: an option (CLI, GUI, right-click) to extract normally without removing anything, and say so in the space check: `--keep-archive` on `extract` and `check`, "Remove the archive during extraction" in the app, "Extract here (keep archive)" in every right-click menu; resumable, journal version 4; tested for ZIP, 7z, tar, `.tar.gz` and split sets, with crashes
- [x] Opening a huge archive must never sit silent: show progress while it is read and checked (a user saw "checking disk space" for 20 minutes). The CLI has a progress bar and the GUI shows "Reading archive… N%" while opening reads the archive. The GUI decodes a compressed tar once before extracting: the run reuses what listing it measured, unless the file changed since
- [x] Nested archives: offer to extract the archives found inside, in place too (CLI `--nested`, and the app offers it)
- [ ] List nested archives recursively without changing anything, with limits on depth, entry count and bytes decoded
- [x] Extract while downloading: read the archive from a URL and never store it (for formats that can be read front to back). Done as `curl URL | hatchzip extract -` for tar and compressed tar; HatchZip itself stays off the network
- [ ] HatchZip Link: list a remote ZIP and download selected files with HTTP Range requests, keeping network access out of the extractor
- [x] Windows Defender quarantining a file mid-run: read each file back before its bytes are cut (see Safety and polish). The read back is in, and Defender refusing a file (error 225) was run for real. A file it removes in the middle of a run was run for real on 2026-12-12 with `.github/workflows/defender-midrun.yml` (https://github.com/xevrion/hatchzip/actions/runs/48948471381): with the run suspended at the EICAR entry, real-time protection left the file in place for 600 s, a Defender scan of the output folder then removed it, and the resumed run stopped with "'eicar\eicar.com' disappeared while it was extracted ... nothing more was cut". The archive still held the entry byte for byte (journal prefix compared, `hatchzip list`, `hatchzip restore`), and all 1023 other files were intact on disk or in the restored archive
- [ ] Package for the AUR, Gentoo GURU and Flatpak. The Homebrew tap, Scoop bucket, PyPI, winget and Chocolatey are live
- [x] File-manager menus: Thunar, COSMIC Files and the Windows 11 top-level menu
- [x] [Steam Deck notes](https://hatchzip.dev/steam-deck.html) for the AppImage in desktop mode and games on microSD
- [x] COSMIC Files context actions (`crates/shell`, files tested, not yet clicked). Older versions use Open with
- [ ] Antivirus false positives: signed Windows builds (unsigned builds get flagged by VirusTotal engines), and an FAQ until then. The macOS app is signed and notarized
- [ ] `.dmg` disk images (requested): read-only UDIF images (zlib, bzip2, LZFSE, LZMA chunks) holding HFS+ or APFS; extracting the files means reading the file system inside. Pure Rust readers exist; in place is possible only partly, per 1 MiB chunk by hole punching, so the plan is keep-archive first ([research](docs/dmg.md))

## GUI, like WinRAR and 7-Zip

- [x] Split the code into a workspace: `core` library, `cli`, `shell`, `gui`
- [x] Choose the GUI framework: Slint (native, no web view, software renderer when there is no GPU)
- [x] Open an archive and browse its contents with file sizes
- [x] Show the space plan before extracting: fits or not, how much is needed, free after
- [x] Task windows for right-click jobs with progress, speed, time left, pause and resume
- [x] Detect half-extracted archives and offer to continue
- [x] Drag and drop archives onto the window (Windows, macOS, X11; Wayland has no file drops in winit yet)
- [x] Settings in the window: kept-free space, verify first, output folder
- [x] Remember settings between runs (keep-free and verify-first, in the per-OS config folder)
- [x] Password dialog, asking again on a wrong password
- [x] "Restore archive" on half-extracted and paused archives
- [x] App icon in the window, and embedded in the Windows exe with a version resource
- [x] Contents as an expandable folder tree
- [x] Light and dark theme following the system
- [x] Falls back to the software renderer when OpenGL won't start (tested with a broken EGL on Linux)
- [ ] Run and click through the GUI on real Windows and macOS
- [x] Optional file association: open `.zip`, `.7z` and `.tar` in HatchZip (the installers already offer HatchZip under "Open with"; on macOS the app handles the open-documents Apple Event)

## Right-click menu and OS integration

- [x] Windows Explorer: HatchZip submenu with "Extract here", "Extract to a new folder" and "Test", per user without admin rights (`crates/shell`; registry keys tested in CI, not yet clicked in a real Explorer)
- [x] Linux: Dolphin service menu, GNOME Files scripts and Nemo actions (`crates/shell`; files tested, not yet clicked)
- [x] Wire `crates/shell` into the GUI: `--register-shell` / `--unregister-shell` (no window, for installers) and a switch in the Settings menu (AppImage registers `$APPIMAGE`)
- [x] Thunar custom actions (`crates/shell`; files tested, not yet clicked)
- [x] Windows 11 top-level context menu in signed installers and the Store package (crates/explorer). Verify a real Explorer click on Windows 11.
- [x] macOS: Finder Quick Actions, one workflow per entry in `~/Library/Services` (`crates/shell`; files tested, not yet clicked in a real Finder)
- [x] App icon: `assets/icon/` (SVG, PNGs 16 to 1024, `.ico`, `.icns`, hicolor set), regenerated by `assets/icon/build.py`; also the site favicon
- [x] Linux desktop entry and AppStream metadata (`packaging/linux/`, pass `desktop-file-validate` and `appstreamcli validate`)
- [x] Windows setup `HatchZip-x64-setup.exe` (Inno Setup, per user, PATH, `hz.exe`, Start menu, "Open with", right-click menu via `--register-shell`): installed, checked and uninstalled on a real Windows runner in the release dry run
- [x] macOS `HatchZip-<arch>.dmg` (ad hoc signed, "Open With" for zip, 7z and tar, CLI and man page inside): built for both architectures; the arm64 one opened, verified and run on a real Mac runner
- [x] Linux `.deb`, `.rpm` (CLI, `hz`, app, man pages, completions, menu entry, icons) and AppImage: installed, run and removed in clean containers in the release dry run
- [ ] Click through the installed apps by hand on real Windows and macOS desktops
- [ ] AUR and Flatpak (the Homebrew tap, Scoop bucket, winget and Chocolatey are live)
- [ ] Code signing for Windows SmartScreen (macOS is signed with a Developer ID and notarized)

## Formats

- [x] ZIP, ZIP64, self-extracting `.exe` ZIPs
- [x] ZIP only: append, remove and rename entries from the command line, keeping the original until the new ZIP is verified (never solid 7z or RAR)
- [ ] Add file, remove and rename actions to the desktop ZIP browser
- [x] ZIP names without the UTF-8 flag in CP932, GBK, Big5, EUC-KR or CP866, detected per archive, CP437 when unsure, `--name-encoding` to choose; recorded in the journal (version 14) so a resume reads them the same way
- [x] The app: show the encoding ZIP names were read as in the contents view, and let it be changed
- [x] 7z, freed one solid block at a time
- [x] Uncompressed tar, including long names, symlinks and hard links
- [x] Split archives (`.001`, `.002`, ...), volumes deleted as they empty
- [x] Free space inside one large file while extracting it (hole punching plus durable resume points): stored and Deflate ZIP entries, tar entries; space really freed on ext4, APFS and NTFS (CI requires it)
- [x] The same inside a 7z solid block (LZMA2 resume points); fixes 7z made with 7-Zip's default settings (#327)
- [x] `.tar.gz` and `.tgz`, freeing the compressed bytes behind the decoder, with resume points at deflate block and gzip member boundaries; space really freed on ext4, APFS and NTFS (CI)
- [x] `.tar.xz`: every xz block start is a free resume point (xz 5.8 writes 24 MiB blocks by default); a single-block file needs the LZMA state saved. See `docs/formats.md`
- [x] `.tar.zst`: a frame start is a free resume point, so multi-frame files are freed frame by frame and the usual single frame is extracted only while the archive is kept. See `docs/formats.md`
- [x] RAR: per file, not per volume, with the crash tests at every commit for RAR 5 and RAR 4 sets and single files; RAR 5 passwords proven by the check value, RAR 4 by decoding the smallest encrypted file; `restore`; fixtures from RAR 6.24 including real RAR 4; tests pass on Linux, CI runs them on macOS and Windows; x86_64 musl release build linked and run locally, aarch64 linked locally but only run in CI
- [x] RAR symbolic links (RAR 5 Unix and Windows links, RAR 4 Unix links), made at the end like tar's
- [x] RAR 5 hard links and file copies
- [ ] RAR: solid archives in place, which needs a decoder whose state can be saved (UnRAR's can't)
- [x] RAR encrypted file names (`-hp`): headers decrypted in Rust, RAR 5 with AES-256 and the check value of the archive encryption header, RAR 4 with AES-128 and RAR 3's SHA-1 key derivation; fixtures from RAR 6.24, single and multi-volume, crash tests at every commit; Windows and macOS only in CI
- [x] RAR: `restore` for encrypted file names, with `--password`, `--password-file` or `--password-stdin`, writing the new end of archive header encrypted like the rest
- [ ] RAR: run the aarch64 musl release build on Arm once (the `linux-arm` release job does it on every release)
- [ ] RAR: with the first release that has it, the manifests that repackage release builds (AUR `hatchzip-bin`, the Homebrew formula and cask, Scoop, winget) should install `LICENSE-UNRAR` and name its license; `hatchzip-bin` also needs `libstdc++`, which the desktop app now links. The source packages (AUR `hatchzip`, Homebrew core) build without the `rar` feature, yet the `.desktop` file offers RAR to them too
- [x] Password-protected ZIP (ZipCrypto, AES) and 7z (AES, encrypted headers too), proven before anything is deleted, never saved (CLI; tested including a real `zip -P` archive through a terminal prompt)
- [x] Codec tests with archives from 7-Zip 25.01: Deflate64, bzip2, LZMA, PPMd in ZIP; LZMA, BCJ+LZMA2, bzip2, Deflate, PPMd in 7z
- [x] Archives over 4 GiB: entries past the 4 GiB mark, crashed and resumed there (sparse test archive, Linux and macOS)
- [x] Tests for XZ in ZIP and Zstandard in 7z (7-Zip 25.01 can't write those): fixtures from 7-Zip 26.05 and py7zr, and archives the tests write themselves with several entries and blocks, extracted in place, with `--keep-archive` and across a crash

## Website

- [x] Plain static page in the spirit of 7-zip.org: downloads, what it does, measured results, limits (`site/`, about 11 KB, no JavaScript, strict CSP)
- [x] Domain: hatchzip.dev, with the canonical URL, sitemap and Open Graph URL filled in
- [x] Deploy with the GitHub Pages workflow
- [x] Screenshots of the GUI

## Safety and polish

- [x] `--skip-damaged`: save what can be saved as `name.damaged` and keep going: ZIP entries stored or deflated (streamed ones too) and 7z, where a solid block goes on past a file that only fails its checksum and loses what follows a decoder failure; refused for compressed tar, RAR, encrypted archives and with `--replace`; journal version 10, exit status 6, a list left in the output folder, `damaged_entries` in `check --json`
- [x] Have the second decoding of a damaged entry bypass the system's cache (`msync(MS_INVALIDATE)` on macOS, `posix_fadvise(POSIX_FADV_DONTNEED)` on Linux, a `FILE_FLAG_NO_BUFFERING` handle on Windows), so a misread the cache holds is told from damage
- [x] Show a `--skip-damaged` extraction in the app with its list, in every language, so it can be completed there: a run that stops at a damaged entry offers to go past it (confirmed first when the archive is removed as it is extracted), and the finished run lists the entries and where the list is saved; "Restore archive" for such an extraction is still refused in the app
- [x] `--skip-damaged` for RAR (UnRAR reports damaged data apart from a failed read) and for encrypted RAR 5, whose headers prove the password for every file; solid RAR and encrypted RAR 4 stay refused
- [x] Read each file back before cutting its bytes from the archive, to catch antivirus quarantine and bad writes: by path, against a CRC-32 of what was written, at every commit and every resume point of a streamed file ([How it works](docs/how-it-works.md#reading-files-back))
- [x] Show "Does this fit?" wherever extraction starts, with output size, space freed, space kept in reserve and why in-place extraction is unavailable when refused
- [x] Windows: reserved names (`CON`, `NUL`, ...), trailing dots and spaces, and forbidden characters are refused before anything is touched
- [x] Paths over 260 characters extract and resume (test runs on Windows CI too)
- [x] Refuse links where other entries need a folder or that others would be written through (#10), and duplicate ZIP names (#11), before anything is touched; a run already stuck making its links says which and why, and finishes once the way is clear
- [ ] Benchmarks on more hardware, including a hard drive and a USB stick
- [ ] Publish a reproducible benchmark including slow cases such as 100,000 tiny files, comparing HDD and SSD results
- [x] macOS CI flake: once in a few runs, `archives_from_tar_gzip_and_pigz_extract_and_resume` found nothing freed after a punch on a fresh `tar -czf` archive. Neither a refusal nor space reported late: macOS `tar` often leaves blocks allocated past the end of the archive it writes, so the test measures against what the archive occupied before the run. Debug builds log the punch probe's verdict and the error of every `F_PUNCHHOLE` that is refused
