# hatchzip-updater

The only HatchZip program that uses the network. The desktop app starts it
when the person has turned on **Check for updates automatically** (the app
asks once, and the answer is no until they say yes) and reads the one line
of JSON it prints. The extractor, the `hatchzip` command and the desktop app
itself still have no networking code: this crate is a workspace of its own,
with its own `Cargo.lock` and [deny.toml](deny.toml), so the repository's
[deny.toml](../deny.toml) ban on networking crates and the release check in
`.github/scripts/no-network.py` keep applying to them unchanged.

## What it does on the network

- `check`: one HTTPS GET of
  `https://github.com/xevrion/hatchzip/releases/latest/download/hatchzip-update.json`,
  following GitHub's redirect to its download host.
- `install`, when the person clicks Update now: the feed again, then one
  HTTPS GET of the release download that replaces this install, such as
  `HatchZip-x64-setup.exe`.

No query string, cookie, account or identifier is sent. A proxy set in
`HTTPS_PROXY`, `ALL_PROXY` or `HTTP_PROXY` (and `NO_PROXY`) is used on
purpose, so the check works where a proxy is the only way out; the proxy
then sees which GitHub address is fetched, and the TLS certificate is still
checked against GitHub's. The system-wide proxy setting of Windows or
macOS is not read. The feed request gives up after a minute. The user agent is
`hatchzip-updater`, without a version or system. Certificates are checked by
the system's own verifier (rustls-platform-verifier), TLS is rustls with
aws-lc, and plain HTTP is refused, redirects included.

## What it checks

- The feed is a JSON envelope: `{"feed": "<description>", "signature": "<minisign signature>"}`.
  The signature is checked against the Ed25519 public key in
  [hatchzip-update.pub](hatchzip-update.pub), compiled into the program,
  before anything in the description is read.
- The description must be for `hatchzip`, name a valid version, and list
  each desktop download with its size, SHA-256 and its own minisign
  signature.
- A version equal to or older than the running one is never offered
  (no downgrades), nor a release candidate to someone on a release.
- A feed published before the newest one already accepted is refused. The
  app keeps the `published` time and passes it back as `--seen`, so an old
  signed feed served again can't hide a newer release.
- A download is checked as it arrives against the size in the feed, and at
  the end against its SHA-256 and its signature; a download that fails any
  of them is deleted.

```text
hatchzip-updater check --current 0.2.0 [--seen 1765800000] [--asset HatchZip-x64-setup.exe]
```

prints `{"status":"update",...}`, `{"status":"current",...}`,
`{"status":"disabled"}` (a build without a key) or `{"status":"error",...}`.
See `src/main.rs`.

## Installing

Windows (the setup and the MSI; the portable zip only opens the download),
macOS (the dmg) and Linux (the AppImage). See `src/install.rs`,
`src/main.rs` and `src/platform/`. The steps below are Windows'; macOS and
Linux differ where noted under their names.

1. `install`, started by the app: refuses with `busy` if any program other
   than the app runs from the install folder, such as an extraction in
   another window or `hatchzip` in a terminal. Otherwise it fetches the
   feed, insists on the version the person agreed to, and downloads the
   file into a new folder with a random name under the user's temporary
   folder (on Linux under `~/.local/state/hatchzip/updater/work`, since
   `/tmp` is often mounted noexec and the helper's copy runs from there).
   The file must match the feed's size, SHA-256 and signature.
   Once HatchZip's own programs are Authenticode-signed (this helper's
   signature tells), the installer must carry a valid Authenticode
   signature too.
2. It copies itself next to the download (the installer replaces its
   file), starts that copy as `apply`, prints `ready`, and the app quits.
3. `apply` waits for the app to exit, then until nothing runs from the
   install folder (ten minutes at most; if something still does, nothing is
   installed). It opens the download so nothing can write to it, checks
   its SHA-256 again through that handle, and runs, with the handle still
   open, `setup.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART
   /CLOSEAPPLICATIONS /LOG=...` or `msiexec /i ... /qn /norestart /l*v ...`
   (from System32). Both install for the current user, so no admin prompt.
   The installer is chosen by the download's name (`*-setup.exe` or
   `*.msi`), never by an argument, and gets thirty minutes.
4. It starts the app again, new version or old, and leaves how it went in
   `%LOCALAPPDATA%\HatchZip\updater\update-result.json` for
   `hatchzip-updater result`, which the app reads on its next start. It
   does not start the app if the app never quit (it is still open) or the
   installer is still running after thirty minutes.

`apply` is started outside the app's process group and, where Windows
allows it, outside its job object, so neither the app quitting nor a
launcher that ends its children can stop it halfway. Its output goes
nowhere: the app reads `install`'s output only up to `ready`.

An interrupted extraction is not running, so it doesn't hold the update
back: its journal sits next to its archive, and every HatchZip version
resumes the journals older versions wrote.

### macOS

- Before downloading, `install` refuses an app macOS runs from a temporary
  copy (opened from Downloads without being moved, "App Translocation")
  and an app in a folder this user can't write to.
- After the download, it mounts the dmg read-only and hidden
  (`hdiutil attach -nobrowse -readonly -noautoopen`) in the work folder,
  checks HatchZip.app with `codesign --verify --strict --deep`. In a
  signed release (built with `HATCHZIP_TEAM_ID`, the APPLE_TEAM_ID
  variable) that check uses a pinned requirement: Apple's chain, the
  identifier `io.github.xevrion.hatchzip`, a leaf certificate of HatchZip's
  team and Apple's Developer ID intermediate. It copies the app out with
  `ditto` and removes the dmg. A build without the team ID (a local or ad
  hoc one) checks only that the signature is valid and names our
  identifier, so there the release key's signature on the dmg is what
  vouches for it.
- `apply` copies the app next to the installed one, checks the copy again
  there and, with a team built in, asks Gatekeeper (`spctl --assess`,
  which includes notarization; the download carries no quarantine flag,
  so macOS would not ask itself). Then it waits as on Windows, checks once
  more that nothing runs from the app, and swaps the two in one rename
  (`renamex_np` with `RENAME_SWAP`), so the install is the old app or the
  new one, never a mix. The old app is then deleted (a failure is reported
  with the result) and the new one opened with `open`.
- Sparkle is not used: it would put networking into the app itself, which
  the release's no-networking check exists to stop, and this helper
  already downloads and checks the update.

### Linux

- The app passes the AppImage file it runs from (`APPIMAGE`), not the
  program inside the AppImage's temporary mount, which disappears when the
  app quits. `install` refuses anything else, and a folder this user can't
  write to.
- "Programs running from the install" are the processes started from the
  AppImage's mount: the runtime gives them the file's path in `APPIMAGE`
  and the mount in `APPDIR`, and their own program lies under `APPDIR`
  (read from `/proc/<pid>/environ` and `/proc/<pid>/exe`, this user's
  processes only). Programs the app started elsewhere, such as the
  browser, inherit both variables but don't count. The runtime itself
  doesn't either: in FUSE mode it forks a process that serves the mount
  and outlives the app by a moment, while the original process becomes
  the app; extracted, it waits for the app and then removes the folder.
- `apply` is started with nothing open but its standard streams, and
  without `APPIMAGE` and `APPDIR`: the runtime leaves descriptors open
  across exec that would keep the old mount alive.
- Copies an earlier install left next to the AppImage
  (`.HatchZip-update-*.AppImage`) are removed before a new one starts.
- After the download, the file must be a type 2 AppImage (`AI` and 2 at
  byte 8 of an ELF file). `apply` copies it next to the installed one,
  with the installed file's permissions (at least executable by its
  owner), checks the copy's SHA-256 against the one the release key
  signed, waits as on Windows, and renames it over the installed file, so
  the file is the old version or the new one; the folder is flushed after
  the rename. The person's own file name
  is kept. It then starts the new AppImage without the old run's
  `APPDIR`, `APPIMAGE`, `ARGV0` and `OWD`.
- The deb, the rpm, Flatpak, Snap and the AUR carry no helper; their
  package managers update them.

## The release key

The release workflow signs every download (`<file>.minisig` next to it) and
writes the feed when the repository variable `UPDATE_SIGNING` is `true`.
Two jobs do it: `update-signer` builds the signing program
(`examples/release-feed.rs`) with no secret in reach, and `update-signing`
only runs that program, in the GitHub environment `update-signing`, which
alone holds the secret `HATCHZIP_UPDATE_KEY` and admits only version tags.
A dependency's build script never runs where the key is. A release fails
when `UPDATE_SIGNING` and the key in `hatchzip-update.pub` don't agree, so
an updater never ships with a key that signs nothing, and no feed goes out
that the shipped updater refuses. Release candidates are published as
prereleases and get signatures but no feed.

Making the key, once:

1. On your own machine, from the repository root:

   ```sh
   cargo run --manifest-path updater/Cargo.toml --example keygen -- ~/hatchzip-update.key
   ```

   This writes the secret key to `~/hatchzip-update.key` (readable only by
   you, not encrypted, since the workflow signs without anyone typing a
   password) and its public half into `updater/hatchzip-update.pub`.
2. Make the environment: GitHub, the repository, **Settings**,
   **Environments**, **New environment**, name `update-signing`. Under
   **Deployment branches and tags**, choose **Selected branches and tags**
   and add the tag rule `v*`. Required reviewers are optional: with them,
   each release waits for someone to approve the signing job.
3. Add the secret to that environment, not to the repository:

   ```sh
   gh secret set HATCHZIP_UPDATE_KEY --env update-signing < ~/hatchzip-update.key
   gh variable set UPDATE_SIGNING --body true
   ```

4. Commit `updater/hatchzip-update.pub` in a pull request. Merge it before
   the next tag: from then on, a tag fails unless both are set.
5. Keep an offline copy of `~/hatchzip-update.key` (a password manager or
   an encrypted drive), then delete it from the machine.

Changing the key later (it leaked, or is lost): the updater trusts every
key in `hatchzip-update.pub`, so

1. run `keygen` again with a new file name; it adds the new public key
   after the old one;
2. release once with both keys in the file, still signing with the old
   key, so installed updaters learn the new one;
3. put the new secret in the environment, and remove the old public key
   from `hatchzip-update.pub` in the release after.

A key that leaked can sign feeds that every updater built before step 2
accepts, until people update past it. If the old key is lost instead,
updaters built before step 2 can't be moved over; their users have to
download a new version by hand.

The key signs releases only; it is not the Windows or macOS code signing
certificate, and the two are checked separately.

Anyone can check a download by hand with
[minisign](https://jedisct1.github.io/minisign/):

```sh
minisign -Vm HatchZip-x64-setup.exe -p updater/hatchzip-update.pub
```

## Development

```sh
cargo test --manifest-path updater/Cargo.toml
cargo clippy --manifest-path updater/Cargo.toml --all-targets -- -D warnings
cargo deny --manifest-path updater/Cargo.toml --locked check
```

The tests serve feeds and downloads from a local HTTP server, signed with
keys made for each test. `Client::local` is the only way to reach plain
HTTP, and only on 127.0.0.1.
