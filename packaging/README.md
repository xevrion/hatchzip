# Packaging

How each download on the releases page is made. The release workflow
(`.github/workflows/release.yml`) does all of it on a tag; this is what it
runs, so any step can be repeated by hand.

| Download | Contents | Built with | On |
|---|---|---|---|
| `hatchzip-<arch>-<os>.tar.gz`, `hatchzip-x86_64-windows.zip` | The CLI, man page, completions | `cargo build`, `tar`, `7z` | Each OS |
| `HatchZip-x64-setup.exe` | App, CLI (`hatchzip.exe` and `hz.exe`) | [Inno Setup 6](https://jrsoftware.org/isinfo.php) | Windows |
| `HatchZip-x64.msi` | The same as the setup | [WiX Toolset 5](https://wixtoolset.org) | Windows |
| `HatchZip-x64-portable.zip`, `HatchZip-arm64-portable.zip` | The setup's files, nothing to install; the app adds the right-click menu from Settings | `7z` | Windows (x64 and ARM64) |
| `HatchZip-aarch64.dmg`, `HatchZip-x86_64.dmg` | `HatchZip.app`, with the CLI and man page inside | `hdiutil`, `codesign`, [dmgbuild](https://dmgbuild.readthedocs.io) | macOS |
| `hatchzip_amd64.deb`, `hatchzip_arm64.deb`, `hatchzip-x86_64.rpm` | App, CLI, `hz` link, man pages, completions, menu entry, icons | [nfpm](https://nfpm.goreleaser.com) | Ubuntu 22.04 (x86_64 and arm64) |
| `HatchZip-x86_64.AppImage` | App | [linuxdeploy](https://github.com/linuxdeploy/linuxdeploy), [appimagetool](https://github.com/AppImage/appimagetool) | Ubuntu 22.04 |
| PyPI `hatchzip` wheels and sdist (not on the releases page) | The CLI | [maturin](https://www.maturin.rs); see [PyPI](#pypi) | Each OS |
| `HatchZip-x64.msixupload` for the Microsoft Store (not on the releases page; built by the `msstore` workflow) | App, CLI (`hatchzip` and `hz` aliases) | MakeAppx, MakePri; see [msstore/README.md](msstore/README.md) | Windows |

Every file gets a `.sha256` next to it. Every package is installed and run
before anything is published: in clean Ubuntu 22.04, Debian 12 (Bookworm),
Debian 13 (Trixie) and Fedora containers for the .deb and .rpm, by a silent
install and uninstall of the setup and of the MSI on the Windows runner, and
by opening the dmg on the Mac runner.

The AUR, winget, Homebrew, Scoop, Chocolatey, Flathub and Snap manifests
are in this folder too: see [Package managers](#package-managers).

The Windows and macOS jobs build the app next to the CLI and package both.
The Linux packages have a job of their own on Ubuntu 22.04 (on both x86_64
and arm64 runners): the app links the C library and fontconfig, so it's
built on the oldest system it should run on, while the CLI inside is the
static musl build from the tarball.

## Why these tools

One tool for everything, [cargo-packager](https://github.com/crabnebula-dev/cargo-packager),
was the other candidate. It's maintained, but its releases ship no binaries
(the latest, 0.11.8, is from November 2025), so every CI job would compile
it first, and the Windows requirements below would need NSIS hooks anyway.
These tools are all prebuilt, pinned by version and SHA-256, and each one
does one thing that's easy to check:

- **nfpm** writes .deb and .rpm from one YAML file, without dpkg or rpmbuild.
- **Inno Setup** is already on GitHub's Windows runners, installs per user
  without admin rights, and its Pascal code makes the PATH edit exact.
- **WiX** writes the MSI from one XML file. It's a .NET tool, installed at
  a fixed version by `build-msi.ps1`. It stays on version 5: WiX 6
  introduced the [Open Source Maintenance Fee](https://docs.firegiant.com/wix/osmf/),
  and WiX 7 won't build until its EULA is accepted.
- **hdiutil** and **codesign** come with macOS; an `.app` is a folder and a
  plist.
- **linuxdeploy** copies in any shared library the app links that isn't on
  every desktop, and **appimagetool** packs the folder. The AppImage runtime
  is pinned too, rather than downloaded at whatever version is newest.

## Icon

`assets/icon/hatchzip.svg` is the master drawing. The 16 and 32 px sizes
use `hatchzip-16.svg` and `hatchzip-32.svg` for legibility. The generated
files are committed so packaging never needs librsvg.

```sh
python3 -I assets/icon/build.py   # needs rsvg-convert
python3 -I packaging/msstore/make-assets.py
bash packaging/play/make-icon.sh  # also needs ImageMagick
bash packaging/play/make-feature-graphic.sh
```

The first command writes the PNGs in `assets/icon/png/`, the Windows ICO,
Linux hicolor icons, Android vectors and the 32 px `site/favicon.svg`.
On macOS it also runs `iconutil` to build `hatchzip.icns` (16 to 512 pt at
1x and 2x). Without `iconutil`, it leaves the existing ICNS in place.

## Linux: .deb and .rpm

`linux/nfpm.yaml` lists every file. It reads them from `dist/pkg/`:

```sh
cargo build --release --locked --bin hatchzip-gui
mkdir -p dist/pkg/completions
cp path/to/static/hatchzip target/release/hatchzip-gui dist/pkg/
dist/pkg/hatchzip man | gzip -9n > dist/pkg/hatchzip.1.gz
dist/pkg/hatchzip completions bash > dist/pkg/completions/hatchzip.bash
dist/pkg/hatchzip completions zsh > dist/pkg/completions/_hatchzip
dist/pkg/hatchzip completions fish > dist/pkg/completions/hatchzip.fish
ln -s hatchzip dist/pkg/hz
dist/pkg/hz completions bash > dist/pkg/completions/hz.bash
dist/pkg/hz completions zsh > dist/pkg/completions/_hz
dist/pkg/hz completions fish > dist/pkg/completions/hz.fish
rm dist/pkg/hz
HATCHZIP_VERSION=0.1.0 HATCHZIP_ARCH=amd64 nfpm package -f packaging/linux/nfpm.yaml -p deb -t dist/hatchzip_amd64.deb
HATCHZIP_VERSION=0.1.0 HATCHZIP_ARCH=arm64 nfpm package -f packaging/linux/nfpm.yaml -p deb -t dist/hatchzip_arm64.deb
HATCHZIP_VERSION=0.1.0 HATCHZIP_ARCH=amd64 nfpm package -f packaging/linux/nfpm.yaml -p rpm -t dist/hatchzip-x86_64.rpm
sh packaging/linux/test-packages.sh   # optional amd64|arm64 arg; docker or DOCKER=podman
```

The CLI is the static musl build from the
tarball, so the packages' only real dependency is the app's C library.
`linux/check-installed.sh` is what the container test checks, and
`test-packages.sh` runs it across `ubuntu:22.04`, `debian:bookworm`, and
`debian:trixie` (plus `fedora:latest` and the AppImage on `amd64`). On
Debian Trixie it also validates the installed desktop entry, AppStream
metadata and `lintian` checks after installing test tools.

Both packages install to `/usr`: `hatchzip`, `hz` (a link to it) and
`hatchzip-gui` in `/usr/bin`, `hatchzip.1.gz` and `hz.1.gz` so
`man hatchzip` and `man hz` work, bash, zsh and fish completions for both
`hatchzip` and `hz`, the desktop entry, AppStream metadata and icons. They
don't add the right-click menu: that lives in each user's home, and a
package runs as root, so the app turns it on.

Desktop entry and metadata checks:

```sh
desktop-file-validate packaging/linux/io.github.xevrion.hatchzip.desktop
appstreamcli validate --no-net --pedantic packaging/linux/io.github.xevrion.hatchzip.metainfo.xml
```

## Linux: AppImage

```sh
sh packaging/linux/build-appimage.sh target/release/hatchzip-gui
```

Build it on the oldest system it should run on: it uses that system's C
library. CI uses Ubuntu 22.04.

## Windows: setup

```powershell
cargo build --release --locked --bin hatchzip-gui
cargo build --release --locked --manifest-path updater\Cargo.toml
# dist\payload: the files of hatchzip-x86_64-windows.zip, plus hatchzip-gui.exe
# and hatchzip-updater.exe
packaging\windows\build-setup.ps1 dist\payload 0.1.0
packaging\windows\test-setup.ps1 dist\HatchZip-x64-setup.exe
```

The setup installs for the current user to
`%LOCALAPPDATA%\Programs\HatchZip`, the folder `install.ps1` uses, with no
admin prompt. It adds a Start menu entry, an entry in Settings > Apps that
uninstalls it, `hz.exe` as a copy of `hatchzip.exe`, the folder on the user
PATH, and HatchZip under "Open with" for .zip, .7z, .tar, .tgz, .gz, .001,
.rar and .r00 files. It runs `hatchzip-gui --register-shell` after
installing and `hatchzip-gui --unregister-shell` before uninstalling.
Uninstalling removes all of it, PATH entry included.

The setup carries a full version resource (company, description, product
name, copyright, version), which Windows shows under Properties > Details
and antivirus engines read. Its compression (`lzma2/max`, solid) is left as
it is: any compressed installer holds high-entropy data, and there is no
measurement showing that another setting changes what the heuristic
engines report.

## Windows: MSI

```powershell
# dist\payload: the same folder as for the setup
packaging\windows\build-msi.ps1 dist\payload 0.1.0
packaging\windows\test-msi.ps1 dist\HatchZip-x64.msi dist\HatchZip-x64-setup.exe
```

`windows/hatchzip.wxs` installs the same files to the same folder as the
setup, for the current user and without an admin prompt (`Scope="perUser"`):
`hatchzip-gui.exe`, `hatchzip.exe`, `hz.exe`, `hatchzip-updater.exe`, the
PowerShell completion script, the README and the three licenses. It adds
the Start menu shortcut, the folder to the user PATH, the same "Open with" keys as the setup, and an
entry in Settings > Apps with the icon and links to hatchzip.dev and the
repository. A deferred custom action runs the installed
`hatchzip-gui --register-shell` after the files are in, and
`--unregister-shell` before they are removed, each with a rollback action
that undoes it if the install fails later on. A new version replaces the
installed one (`MajorUpgrade`, keyed by the `UpgradeCode`, which never
changes); Windows Installer versions are three numbers, so a pre-release
like 0.2.0-beta.1 is built as 0.2.0.

The setup and the MSI are separate products to Windows, so each refuses to
install while the other is installed: the MSI with a launch condition on
the setup's uninstall entry, the setup by asking Windows Installer for a
product with the MSI's UpgradeCode. A per-user MSI has no key under
`HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall`: Windows
Installer keeps its Settings > Apps entry itself, so `test-msi.ps1` also
reads the installed product's name, version, publisher and links from
Windows Installer. It tries both refusals too.

`build-msi.ps1` checks that the payload holds exactly the files the `.wxs`
lists, since, unlike the setup, the MSI names each file. A file added to the
zip has to be added there too.

## Windows 11 Explorer menu

With menu signing enabled, the setup and MSI install `hatchzip_explorer.dll` and
`HatchZip.Menu.msix` beside the GUI. The latter contains only an identity,
logos and registrations. The [Store manifest](msstore/AppxManifest.xml)
supplies the same COM classes and verbs to both packages. The Store
includes the DLL directly and manages registration itself.

The installers already run `hatchzip-gui --register-shell` and
`--unregister-shell`, as does the MSI rollback sequence. On Windows 11,
registration uses `Add-AppxPackage -ExternalLocation` with the installation
directory. Uninstall and switching off Explorer integration remove the
current user's `Xevrion.HatchZip.Menu` package. The classic registry
entries still work on Windows 10 and under **Show more options**.
Portable builds and unsigned dry runs omit the DLL and MSIX. An untrusted
test certificate or a policy blocking package installation leaves the
classic entries available.

To enable menu signing, set the Actions variable `WINDOWS_MENU_PUBLISHER`
to the exact subject of the signing certificate, including the field order.
Use the test certificate's subject for test signing. For SignPath, keep
the existing `programs` configuration and add `programs-menu` from
[programs-menu.xml](../.signpath/artifact-configurations/programs-menu.xml).
After enabling it for the relevant policy, set `SIGNPATH_MENU_RELEASES`
or `SIGNPATH_MENU_DRY_RUNS` to `true` for tags or manual runs respectively.
Without the publisher or the corresponding SignPath opt-in, the workflow
warns and signs the normal programs and installers with the classic menu.
The Windows SDK packs the sparse manifest with `/nv` because the programs
live outside it. Both files go through the programs signing request and
signature checks before either installer is built.

Windows CI loads the DLL without Explorer and checks the submenu and folder
command. For a manual check, sign out and back in if Explorer has cached
the old menu. Select two disposable ZIPs with spaces in their names, choose
**HatchZip**, then **Extract here (keep archive)**. Compare both outputs
and check both archives remain. Try **Pack with HatchZip** on a folder and
on its background, then turn integration off and check both menus disappear.

## Windows: signing

The release workflow can sign everything Windows runs with Authenticode:
`hatchzip.exe`, `hatchzip-gui.exe` and `hatchzip-updater.exe` right after
the build, so the zip, the setup and the MSI all carry signed copies
(`hz.exe` is a copy of `hatchzip.exe`), then the setup and the MSI once
they are built. The setup's uninstaller is signed with the programs: Inno
Setup writes it unsigned first, and the setup is built with the signed copy
(see `build-setup.ps1`).
Each signed file is checked for a valid, timestamped signature before it
replaces the unsigned one, and the install tests run on the signed
installers and check that every program they install is signed,
`unins000.exe` included.

A dry run on SignPath's `test-signing` policy is checked the same way,
except that the test certificate is self-signed, so a chain ending in an
untrusted root is accepted there (`TEST_CERTIFICATE` in the workflow). A
tag never accepts it, so a release can't ship with the test certificate.

Signing runs when one of the two services below is set up, and is skipped
otherwise; the workflow log says which one it used. Builds of a tag are
signed only when the repository variable `SIGN_RELEASES` is `true`, so a
release can still go out unsigned while the release certificate is set up.
Dry runs (the workflow run by hand without a tag) are signed only
when the repository variable `SIGN_DRY_RUNS` is `true`, since a signing
policy can wait for a person to approve each request. If both services are
set up, SignPath is used.

Secrets and variables are created under the repository's Settings >
Secrets and variables > Actions.

**SignPath** ([signpath.io](https://signpath.io); free for open source
through the [SignPath Foundation](https://signpath.org)):

1. In the SignPath project, add the predefined trusted build system
   "GitHub.com" and link it to the project.
2. Create two artifact configurations with the slugs `programs` and
   `installers`, from `.signpath/artifact-configurations/programs.xml` and
   `installers.xml`. SignPath keeps artifact configurations in the project,
   so these files are the copies to paste in; change both together.
3. Create a signing policy, and an API token for a user that can submit
   signing requests with it.

| Kind | Name | Value |
|---|---|---|
| Secret | `SIGNPATH_API_TOKEN` | The API token |
| Variable | `SIGNPATH_ORGANIZATION_ID` | The organization ID |
| Variable | `SIGNPATH_PROJECT_SLUG` | The project slug |
| Variable | `SIGNPATH_SIGNING_POLICY_SLUG` | The signing policy slug, such as `release-signing` |

The workflow uploads the files to sign as the artifacts `signing-programs`
and `signing-installers`, which SignPath downloads (the Windows job has
`actions: read` for that), and waits up to 2.5 hours for each request. The
publish job leaves those two artifacts out, since they hold unsigned
copies.

With the SignPath Foundation's production certificate, a person approves
each signing request in the SignPath web app; the test certificate signs at
once. A release sends two requests, the programs first and then the
installers built from them, so watch for the second one too. A request left
unapproved for 2.5 hours fails the Windows job, and with it the release.

**Azure Artifact Signing** (formerly Trusted Signing): an Artifact Signing
account with a certificate profile, and an app registration with a client
secret that has the "Artifact Signing Certificate Profile Signer" role on
the account.

| Kind | Name | Value |
|---|---|---|
| Secret | `AZURE_TENANT_ID` | The directory (tenant) ID |
| Secret | `AZURE_CLIENT_ID` | The app registration's client ID |
| Secret | `AZURE_CLIENT_SECRET` | The app registration's client secret |
| Variable | `AZURE_SIGNING_ENDPOINT` | The account's endpoint, such as `https://eus.codesigning.azure.net/` |
| Variable | `AZURE_SIGNING_ACCOUNT` | The signing account name |
| Variable | `AZURE_CERTIFICATE_PROFILE` | The certificate profile name |

Files are signed with SHA-256 and timestamped by
`http://timestamp.acs.microsoft.com`.

Either way, the uninstaller the setup writes on the user's machine
(`unins000.exe`) is not signed: Inno Setup signs it while compiling, through
its `SignTool` setting, which needs a signing command on the build machine
rather than a service the workflow calls afterwards.

## macOS: dmg

```sh
cargo build --release --locked --bin hatchzip-gui --target aarch64-apple-darwin
python3 -m venv .venv
.venv/bin/pip install --no-deps --require-hashes -r packaging/macos/requirements-dmg.txt
DMGBUILD=.venv/bin/dmgbuild sh packaging/macos/build-dmg.sh aarch64 \
    target/aarch64-apple-darwin/release/hatchzip-gui dist/hatchzip-aarch64-macos
sh packaging/macos/test-dmg.sh dist/HatchZip-aarch64.dmg
```

The last argument of `build-dmg.sh` is the unpacked CLI tarball for the same
architecture. `macos/Info.plist` declares zip, 7z and tar as documents
HatchZip can open, so it shows up in Finder's "Open With" without replacing
Archive Utility as the default.

The dmg opens as a fixed window with the app on the left, Applications on
the right and an arrow between them. [dmgbuild](https://dmgbuild.readthedocs.io)
writes that layout into the dmg's `.DS_Store` itself, without Finder or a
logged in session; `macos/dmg-settings.py` holds its settings. The window's
size and the icons' places are in `macos/dmg-background/layout.json`, which
`macos/dmg-background/make.py` also draws the background from; the 1x, 2x
and combined TIFF images it writes are committed, so the build doesn't need
Pillow.

From 0.1.12 the app, the dmg and the CLI are signed with a Developer ID
("Developer ID Application: Yash Bavadiya (YUM7LHFL47)") and notarized, with
the ticket stapled to the dmg (see the next section). They open without a
warning; at most macOS asks once whether to open an app downloaded from the
internet. They need macOS 11 or later. The first update from an earlier
build may ask once more for access to protected folders, because the
signature changed.

Releases before 0.1.12 are signed ad hoc and not notarized, so macOS asks
before their first launch: on macOS 15 and later, allow the app in System
Settings > Privacy & Security; on macOS 14 and earlier, Control-click it in
Applications and choose Open.

The CLI, its man page and its shell completions are inside the app. To use
them from a terminal:

```sh
app=/Applications/HatchZip.app/Contents
sudo mkdir -p /usr/local/bin /usr/local/share/man/man1
sudo ln -sf "$app/MacOS/hatchzip" /usr/local/bin/hatchzip
sudo ln -sf "$app/MacOS/hatchzip" /usr/local/bin/hz
sudo ln -sf "$app/Resources/man/man1/hatchzip.1" /usr/local/share/man/man1/hatchzip.1
sudo ln -sf "$app/Resources/man/man1/hatchzip.1" /usr/local/share/man/man1/hz.1
# zsh: macOS's own zsh looks in /usr/local/share/zsh/site-functions on
# Intel and Apple Silicon alike; Homebrew's zsh looks under its prefix.
link_zsh() {
    sudo mkdir -p "$1"
    sudo ln -sf "$app/Resources/completions/_hatchzip" "$app/Resources/completions/_hz" "$1/"
}
link_zsh /usr/local/share/zsh/site-functions
command -v brew >/dev/null && link_zsh "$(brew --prefix)/share/zsh/site-functions"
# bash, once
for f in hatchzip.bash hz.bash; do
    line="source $app/Resources/completions/$f"
    grep -qxF "$line" ~/.bash_profile 2>/dev/null || echo "$line" >> ~/.bash_profile
done
# fish
mkdir -p ~/.config/fish/completions
ln -sf "$app/Resources/completions/hatchzip.fish" "$app/Resources/completions/hz.fish" ~/.config/fish/completions/
```

## macOS: signing and notarization

The release workflow can sign the macOS downloads with a Developer ID
Application certificate and have Apple notarize them:

1. `hatchzip` and `hatchzip-gui` of both architectures are signed right
   after the build, with a secure timestamp and the hardened runtime
   (`codesign --timestamp --options runtime`), so the smoke tests, the
   tarballs and their checksums all use the signed programs.
2. `build-dmg.sh` signs the two programs inside `HatchZip.app`, then the
   bundle, inside out and without `--deep`, then builds the dmg and signs
   it too. The app needs no entitlements: it draws with OpenGL or the
   software renderer, has no JIT, loads no unsigned libraries and sends no
   Apple Events.
3. Each dmg is notarized (`xcrun notarytool submit --wait`) and the ticket
   is stapled to it. The ticket covers the app and the CLI inside, and the
   dmg is the outermost container, so the app itself is not stapled
   separately; once copied out of the dmg, Gatekeeper finds its ticket
   online.
4. The CLI in each tarball is notarized as a zip of the binary, since
   notarization doesn't take a tar.gz. A bare binary can't hold a stapled
   ticket, so Gatekeeper looks it up online.
5. The job checks the result: a Developer ID signature with the hardened
   runtime on the CLI, `stapler validate` and `spctl` on the dmg, and
   `codesign --verify --deep --strict` and `spctl` on the app inside it.
   Notarization that ends in any status but Accepted fails the job, with
   Apple's log printed.

Stapling changes the dmg, so its checksum is taken afterwards, and the
publish job's build provenance covers the final files.

Signing runs only when every secret below is set. Builds of a tag are
signed only when the repository variable `SIGN_MACOS` is `true`; with it on
and a secret missing, the job fails instead of publishing an unsigned app.
Dry runs are signed when `SIGN_DRY_RUNS` is `true`, the same variable the
Windows job reads. Otherwise the app is signed ad hoc and nothing is
notarized, as before.

| Kind | Name | Value |
|---|---|---|
| Secret | `MACOS_CERT_P12` | The Developer ID Application certificate and its private key, as a base64 `.p12` |
| Secret | `MACOS_CERT_PASSWORD` | The `.p12` export password |
| Secret | `APPLE_API_KEY_P8` | The App Store Connect API key, the contents of `AuthKey_<id>.p8` |
| Secret | `APPLE_API_KEY_ID` | The API key's Key ID |
| Secret | `APPLE_API_ISSUER_ID` | The API key's Issuer ID |
| Variable | `APPLE_TEAM_ID` | The 10-character Team ID, shown in the certificate's name and under Membership details on developer.apple.com |

The certificate is imported into a keychain the job creates with a random
password and deletes when it ends, whether it passed or not. The `.p12` and
`.p8` are written to the runner's temporary folder, readable only by the
job's user, and removed after use. The identity is picked by the Team ID,
so a certificate of another team fails the job.

To set it up, on a Mac signed in to the Apple Developer account:

1. **The Developer ID Application certificate.** In Xcode, Settings >
   Accounts, select the team, Manage Certificates, then + > Developer ID
   Application. Only the Account Holder can create one. (Or, without
   Xcode: create a certificate signing request in Keychain Access,
   Certificate Assistant > Request a Certificate From a Certificate
   Authority, saved to disk, upload it at developer.apple.com >
   Certificates, Identifiers & Profiles > Certificates > + > Developer ID
   Application, choose the G2 Sub-CA, and open the downloaded `.cer`.) Then
   in Keychain Access, under My Certificates, select "Developer ID
   Application: <name> (<team ID>)" with its private key, File > Export
   Items, save it as `cert.p12` with a strong password.
2. **The App Store Connect API key.** In App Store Connect, Users and
   Access > Integrations > App Store Connect API > Team Keys, generate a key
   with the Developer role. Download `AuthKey_<key id>.p8`: it can be
   downloaded only once. Note the Key ID next to it and the Issuer ID above
   the list.
3. **The secrets and variables**, read from the files so nothing is pasted
   into a terminal's history, from the folder holding the files:

   ```sh
   base64 -i cert.p12 | gh secret set MACOS_CERT_P12 --repo xevrion/hatchzip
   gh secret set MACOS_CERT_PASSWORD --repo xevrion/hatchzip   # prompts for it
   gh secret set APPLE_API_KEY_P8 --repo xevrion/hatchzip < AuthKey_XXXXXXXXXX.p8
   gh secret set APPLE_API_KEY_ID --repo xevrion/hatchzip      # prompts: the Key ID
   gh secret set APPLE_API_ISSUER_ID --repo xevrion/hatchzip   # prompts: the Issuer ID
   gh variable set APPLE_TEAM_ID --repo xevrion/hatchzip --body XXXXXXXXXX
   ```

   Then delete `cert.p12` and keep the `.p8` somewhere safe, or revoke the
   key and make a new one when it's needed again.
4. **A dry run.** Turn on signed dry runs, run the release workflow on a
   branch, and check the macos job: the import step prints the identity,
   each notarization ends "Accepted", and "check the signatures" passes.
   Download the `macos` artifact and open a dmg on a Mac: it opens without
   a warning.

   ```sh
   gh variable set SIGN_DRY_RUNS --repo xevrion/hatchzip --body true
   gh workflow run release --repo xevrion/hatchzip --ref <branch>
   ```

   `SIGN_DRY_RUNS` also signs the Windows dry runs when SignPath or Azure is
   set up, which may wait for a person to approve the request; set it back
   to `false` afterwards if that's not wanted. Once the dry run passes, sign
   the releases:

   ```sh
   gh variable set SIGN_MACOS --repo xevrion/hatchzip --body true
   ```

A Developer ID certificate is valid for five years. Apps signed with it
keep working after it expires, since the signature is timestamped; new
releases need a new certificate in `MACOS_CERT_P12`.

## Update helper

`hatchzip-updater` (`updater/`, its own workspace; see
[updater/README.md](../updater/README.md)) ships next to the desktop app in
the downloads that update themselves when the person says so: the setup,
the MSI and the portable zip on Windows (`hatchzip-updater.exe`), the dmg
(`HatchZip.app/Contents/MacOS/hatchzip-updater`) and the AppImage
(`usr/bin/hatchzip-updater`). It is signed like the other programs, but
not checked by `no-network.py`: it is the one program allowed to connect.
The CLI downloads, the deb, the rpm, the Microsoft Store package, Flatpak
and Snap don't carry it, and without it the app has no update checks.
Package managers that install the setup, the portable zip or the dmg
(winget, Chocolatey, Scoop, the Homebrew cask) get it with them.

The release workflow also signs every download with the release key
(`<file>.minisig`) and writes the update feed, `hatchzip-update.json`,
once the key exists; the steps to make it are in updater/README.md.

## PyPI

`pip install hatchzip` (or `pipx install hatchzip`, `uv tool install
hatchzip`) puts the `hatchzip` command on PATH. `pyproject.toml` at the root
of the repository has maturin build the CLI crate as a plain program inside
a wheel (`bindings = "bin"`), with the `rar` feature and the version from
Cargo; there is no Python module. The wheel holds `hatchzip` and the three
license files; not `hz`, the man page or the completions, which
`hatchzip man` and `hatchzip completions <shell>` print.

The release workflow builds, on every run:

| Wheel | Built on |
|---|---|
| Linux x86_64, manylinux2014 (glibc 2.17 or newer); Linux aarch64, manylinux_2_28 (glibc 2.28 or newer) | The manylinux containers, aarch64 cross compiled (the 2014 ARM cross compiler can't build UnRAR's C++14) |
| Linux x86_64 and aarch64, musllinux 1.2 (Alpine and others) | The musl cross containers |
| macOS universal2 (Intel and Apple Silicon in one binary) | macOS 15 |
| Windows x64 | Windows Server 2025 |

plus an sdist, which pip builds from source on any other system with Rust
and a C++ compiler. The Linux x86_64 glibc, macOS and Windows wheels are
installed into a fresh venv and smoke tested like the other downloads.

On a tag, the `pypi` job uploads them after the GitHub release is
published, with [Trusted
Publishing](https://docs.pypi.org/trusted-publishers/): PyPI trusts
`release.yml` in `xevrion/hatchzip`, run in the `pypi` environment, so no
API token exists anywhere. It does nothing until the repository variable
`PUBLISH_PYPI` is `true`. PyPI never lets a file be replaced, so a version
it already has is skipped; a broken release is fixed with a new version.

These wheels are built by maturin, not repackaged from the release
tarballs, so their binaries are not the ones the signing steps above sign.
On macOS that is fine in practice: pip writes the files itself and doesn't
mark them as downloaded, so Gatekeeper doesn't check them, and the Apple
Silicon half carries the linker's ad hoc signature, which is all macOS
needs to run it. On Windows the program in the wheel is unsigned, like
every Windows download until Windows signing is set up.

### Setting it up, once

The name is free on PyPI today, but a pending publisher does not reserve
it: the name is only taken by the first upload, by whoever uploads first.
So do this before tagging 0.1.13, and let that release publish it.

1. Create an account at <https://pypi.org/account/register/>, verify the
   email address, and turn on two-factor authentication (Account settings,
   Two factor authentication). PyPI requires 2FA before it lets an account
   publish.
2. Go to <https://pypi.org/manage/account/publishing/> and, under "Add a
   new pending publisher", choose GitHub and fill in:

   | Field | Value |
   |---|---|
   | PyPI Project Name | `hatchzip` |
   | Owner | `xevrion` |
   | Repository name | `hatchzip` |
   | Workflow name | `release.yml` |
   | Environment name | `pypi` |

3. In the repository, Settings, Environments, New environment, named
   `pypi`. Under "Deployment branches and tags", choose "Selected branches
   and tags" and add the tag rule `v*`, so nothing but a release tag can
   publish. Required reviewers are optional: with yourself as one, every
   upload waits for a click in the run.
4. Settings, Secrets and variables, Actions, Variables, New repository
   variable: `PUBLISH_PYPI` = `true`.
5. Tag the release as usual. When the run is done,
   <https://pypi.org/project/hatchzip/> exists, the pending publisher has
   become the project's trusted publisher, and `pipx install hatchzip`
   works. If the `pypi` job failed, fix the setup and rerun only that job.

To stop publishing, set `PUBLISH_PYPI` to anything else; to cut PyPI off
entirely, remove the trusted publisher on the project's Publishing page.

To build a wheel by hand, with Rust and a C++ compiler:

```sh
pipx run maturin build --release --locked --out dist
pipx install dist/hatchzip-*.whl
```

## Package managers

The manifests for the AUR, winget, Homebrew, Scoop, Chocolatey, Flathub and
Snap live here, ready to submit. They install the release downloads above,
checked against their published `.sha256`, except the AUR `hatchzip`
package, the homebrew-core formula, the Flatpak and the snap, which build
from the tagged source. The Flatpak and the snap build without the `rar`
feature, since UnRAR's license is not a free software license.

| Folder | Package | Installs |
|---|---|---|
| `aur/hatchzip-bin/` | AUR `hatchzip-bin`, x86_64 | CLI, `hz`, app, man pages, completions, menu entry, icons, licenses. The CLI is the static tarball build, the app comes from the .deb |
| `aur/hatchzip/` | AUR `hatchzip`, x86_64 and aarch64 | The same files, built from source with `cargo build --release` |
| `winget/manifests/x/Xevrion/HatchZip/<version>/` | winget `Xevrion.HatchZip` | `HatchZip-x64-setup.exe`, per user, silent. Not the MSI yet: see below |
| `homebrew/Formula/hatchzip.rb` | tap formula, macOS and Linux, arm64 and x86_64 | CLI, `hz`, man pages, completions, from the tarballs |
| `homebrew/Casks/hatchzip.rb` | tap cask, macOS | `HatchZip.app` from the dmg, plus the CLI, `hz` and man page inside it |
| `homebrew/core/hatchzip.rb` | for a later homebrew-core pull request | CLI built from source |
| `scoop/hatchzip.json` | Scoop | CLI and `hz` from `hatchzip-x86_64-windows.zip` |
| `chocolatey/` | Chocolatey `hatchzip` | `HatchZip-x64-setup.exe`, per user, silent. See [chocolatey/README.md](chocolatey/README.md) |
| `flatpak/` | Flathub `io.github.xevrion.hatchzip`, x86_64 and aarch64 | App and CLI, built from source, no RAR. See [flatpak/README.md](flatpak/README.md) |
| `snap/` | Snap Store `hatchzip`, amd64 and arm64 | App and CLI, built from source, no RAR. See [snap/README.md](snap/README.md) |

The formula and the cask both put `hatchzip` on PATH, so a Mac user
installs one or the other: the cask when they want the app too.

winget lists only the setup. Its manifests can list an MSI next to it for
the same architecture and scope, since installers differ by type, but
v0.1.3, the release the manifests are at, has no MSI, and
`update-manifests.py` only swaps the checksums of installers a manifest
already lists. Once a release ships `HatchZip-x64.msi`, it can be added as a
second installer with `InstallerType: wix` and an `AppsAndFeaturesEntries`
entry carrying the MSI's `UpgradeCode` (in `windows/hatchzip.wxs`), and
`HatchZip-x64.msi` added to `ASSETS` in the script.

### Before each release

In [CHANGELOG.md](../CHANGELOG.md), rename `## [Unreleased]` to the version and its date, as in `## [0.2.1] - 2026-12-20`, add an empty `## [Unreleased]` above it, and merge that before pushing the tag. The release workflow publishes the tag's section as the release notes; a tag with no section gets GitHub's generated list of pull requests instead.

### After each release

The release workflow runs `update-manifests.py` after publishing and
uploads the result as the `package-manifests` artifact of the run. It
pushes nothing. To do the same by hand:

```sh
python3 packaging/update-manifests.py v0.1.3
git diff packaging
```

It reads the version the manifests are at now, downloads that release's
`.sha256` files and the new release's, and swaps each checksum for the new
one of the same download, along with the version, the URLs, `pkgrel`, the
winget `ReleaseDate` and the winget version folder. A checksum it can't
match to a download stops it before it writes anything. Commit the result,
then publish each one as below. The Flatpak is updated by hand, as
[flatpak/README.md](flatpak/README.md) describes, since it names the tag's
commit and needs its crate list regenerated.

To see which manifests lag behind `Cargo.toml`:

```sh
sh packaging/check-versions.sh           # one line per manifest
sh packaging/check-versions.sh --strict  # the same, and exits 1 on any drift
```

It reads the version of both AUR packages, Chocolatey, the Homebrew cask,
tap formula and homebrew-core formula, Scoop, the snap, the Flatpak tag,
the newest release in the Flatpak metainfo and the newest winget folder,
and marks each one that differs from `Cargo.toml` as `DRIFT`. It reads
files only.

The script has offline tests, which run it on a copy of the manifests with
stand-in checksums and no network. Run them after changing the script or
the shape of a manifest:

```sh
python3 -I -m unittest discover packaging/tests
```

Chocolatey, Flathub and the Snap Store are published as their own READMEs
describe.

### Publishing, the first time

None of this is automated: each registry is published from the owner's own
account.

**AUR.** Create an account at <https://aur.archlinux.org/register> and add
an SSH public key under My Account. Then, for `hatchzip-bin` and again for
`hatchzip`:

```sh
git clone ssh://aur@aur.archlinux.org/hatchzip-bin.git aur-hatchzip-bin
cp packaging/aur/hatchzip-bin/PKGBUILD aur-hatchzip-bin/
cd aur-hatchzip-bin
makepkg --printsrcinfo > .SRCINFO
makepkg -si                 # on Arch: build, install and try it once
namcap PKGBUILD *.pkg.tar.zst
git add PKGBUILD .SRCINFO
git commit -m "hatchzip-bin 0.1.2"
git push origin HEAD:master
```

Cloning a name nobody has taken yet gives an empty repository, and the
first push creates the package. The AUR only accepts the `master` branch.
For later versions, copy the updated PKGBUILD, regenerate `.SRCINFO` and
push again.

**winget.** Either let `wingetcreate` fork and open the pull request, with a
GitHub token that has the `public_repo` scope:

```powershell
winget install Microsoft.WingetCreate
wingetcreate submit --token <token> packaging\winget\manifests\x\Xevrion\HatchZip\0.1.2
```

or fork [microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs),
copy the folder to the same path in the fork, and open the pull request by
hand. On Windows, check it first:

```powershell
winget validate --manifest packaging\winget\manifests\x\Xevrion\HatchZip\0.1.2
winget settings --enable LocalManifestFiles   # once, as administrator
winget install --manifest packaging\winget\manifests\x\Xevrion\HatchZip\0.1.2
```

The first pull request is reviewed by hand, the installer is scanned, and
a bot asks for the Microsoft CLA to be signed. Later versions go the same
way, or with `wingetcreate update Xevrion.HatchZip --version <version>
--urls <setup URL> --submit`.

**Homebrew.** Create a public repository named `xevrion/homebrew-tap` and
copy `Formula/` and `Casks/` into it:

```sh
gh repo create xevrion/homebrew-tap --public --clone
cp -r packaging/homebrew/Formula packaging/homebrew/Casks homebrew-tap/
cd homebrew-tap
git add Formula Casks
git commit -m "hatchzip 0.1.2"
git push
brew install xevrion/tap/hatchzip           # then check it works
brew test xevrion/tap/hatchzip
```

`homebrew/core/hatchzip.rb` is for later. homebrew-core takes software
that is notable enough (`brew audit --new` checks the stars, forks and
watchers) and builds it from source. When it qualifies, fork
[Homebrew/homebrew-core](https://github.com/Homebrew/homebrew-core), add
the file as `Formula/h/hatchzip.rb`, run `brew audit --new --formula
hatchzip`, `brew install --build-from-source hatchzip` and `brew test
hatchzip`, and open the pull request. Then drop the formula from the tap,
so the two don't shadow each other; the cask stays in the tap.

**Scoop.** Create a public bucket repository, for example from
[ScoopInstaller/BucketTemplate](https://github.com/ScoopInstaller/BucketTemplate),
named `xevrion/scoop-bucket`, and add the manifest as `bucket/hatchzip.json`:

```sh
gh repo create xevrion/scoop-bucket --public --clone \
    --template ScoopInstaller/BucketTemplate
cp packaging/scoop/hatchzip.json scoop-bucket/bucket/
cd scoop-bucket
git add bucket/hatchzip.json
git commit -m "hatchzip: Add version 0.1.2"
git push
```

The manifest's `checkver` and `autoupdate` let Scoop's own tools update it:
the template's scheduled workflow does that inside the bucket repository,
if it is left enabled. Once HatchZip is well known, the same file can go to
[ScoopInstaller/Main](https://github.com/ScoopInstaller/Main) by pull
request.

## What the packages expect from `hatchzip-gui`

- `--help` prints and exits without opening a window or needing a display:
  the Linux and macOS tests run it to prove the app starts.
- `--register-shell` and `--unregister-shell` exit when done, with no window.
- On Windows, the exe carries `assets/icon/hatchzip.ico` as its first icon
  resource (the right-click menu, Start menu and "Open with" all show icon 0
  of the exe) and a version resource. `hatchzip.exe` carries a version
  resource too (`crates/cli/build.rs`), with the same product and company
  names.
- On Linux, the window's Wayland app ID and X11 class are
  `io.github.xevrion.hatchzip`, so the desktop shows the menu entry's icon.
- Inside an AppImage the program runs from a temporary mount, so
  `--register-shell` should point the menu at `$APPIMAGE`, not at its own path.
- On macOS, "Open With" and drops on the Dock icon arrive as an Apple Event,
  not as a command line argument.
