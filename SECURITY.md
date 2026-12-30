# Security policy

## Supported versions

Security fixes go into the latest release, and into `main` until the next one. Older releases are not patched; update to the latest from the [releases page](https://github.com/xevrion/hatchzip/releases/latest).

| Version | Supported |
|---|---|
| Latest release | Yes |
| Older releases | No |

## Reporting a vulnerability

Report vulnerabilities privately through GitHub's [private vulnerability reporting](https://github.com/xevrion/hatchzip/security/advisories/new) (the Security tab, then "Report a vulnerability"). Do not open a public issue.

You can expect an initial response within seven days. Once the issue is confirmed, a fix is prepared privately and published together with an advisory. Reporters are credited unless they prefer otherwise.

When reporting, attach a minimal crafted archive that reproduces the problem rather than a real download.

Findings from automated scanners are accepted only when they have been confirmed to be real and reachable in HatchZip.

## What HatchZip does and does not do

- It works only with local files: it reads the archive it is given, writes the extracted files, and shrinks or deletes the archive as it goes.
- The extractor (the engine, the `hatchzip` command and the desktop app) makes no network connections of its own. It has no HTTP, TLS or DNS code; CI runs `cargo deny` against a ban list of HTTP, TLS and socket crates ([deny.toml](deny.toml)), so one entering the dependency tree fails the build. The one connection it opens is on Linux, to the D-Bus session bus, through zbus: the desktop app for accessibility, and both programs for the Secret Service when saved passwords are used. That is a local socket at the address the desktop session puts in `DBUS_SESSION_BUS_ADDRESS`; zbus would also follow a `tcp:` or `unixexec:` address put there, which no desktop sets by default. The desktop app's links, such as the GitHub repository in the About window, the latest release under Help, Check for updates, and the full release notes in the What's new window, are handed to your web browser only when you click them.
- It has no telemetry and no accounts. Update checks are opt-in and made by a separate program: if you turn on Check for updates automatically (the desktop app asks once, and it is off unless you say yes), `hatchzip-updater` fetches one file from GitHub at most once a day. The file is signed with HatchZip's release key (Ed25519, minisign), and the helper refuses it unless the signature checks out, it names a version newer than the one running, and it is not older than the last one accepted. When you click Update now, the helper downloads the one installer for your install and checks its size, SHA-256 and release-key signature, plus its Authenticode or Developer ID signature, before it runs. Both requests are plain HTTPS GETs with no ID, cookie or query string. The extractor itself never connects. It collects nothing and sends nothing about you. The desktop app's "What's new" window and its reminder that a version is old use only the release notes and the source date built into the program.
- It never saves archive passwords, unless you turn on saved passwords (`hatchzip passwords add`, or Settings, Passwords in the app). They are then kept only in the system's password store: the login keychain on macOS, Credential Manager on Windows (on this computer only, not roaming) and the Secret Service on Linux, reached over the D-Bus session bus as above. They are never written to a file or a log, and nothing prints them.
- It decrypts encrypted archives, and encrypts in three places. `hatchzip pack --encrypt` writes encrypted ZIP archives with WinZip AES-256 (AE-2) entries, and with `--format 7z --keep-source` writes 7z archives whose non-empty file blocks and index are encrypted with AES-256, so names, sizes, modes and times also need the password. In a ZIP each file gets its own random salt and derived key, and a 7z archive gets one random salt and a fresh random IV for each block, as those formats specify; a ZIP leaves names, sizes, modes, times and link targets readable, while the 7z header is encrypted too. `hatchzip convert --encrypt` writes the same encrypted ZIP from the archive it converts. `hatchzip restore` on a RAR with encrypted file names writes the archive's end header back encrypted like the rest, with the password given, as the format requires (AES-256-CBC for RAR 5, AES-128-CBC for RAR 4); its IV (RAR 5) or salt (RAR 4) comes fresh from the operating system's random source, and the key is derived as the format specifies, for RAR 5 with the archive's own salt and iteration count. Passwords are never written to a file or log; they are held in memory for the command and, when saved passwords are enabled, in the system's password store. An encrypted archive uses the cipher its creator chose. ZIP's legacy ZipCrypto is broken: with about 12 known bytes of one file, tools such as bkcrack recover the contents without the password. HatchZip opens ZipCrypto archives so that old archives stay usable; do not count on one to keep data private, and use ZIP AES-256 or 7z AES-256 instead. RAR 4 derives its key with SHA-1, ZIP AES with PBKDF2-HMAC-SHA1, and 7z pack with SHA-256 and 2^19 rounds, as those formats specify. An `.sfv` check uses CRC32 and detects damage, not tampering; use `--sha256` for that.
- The Windows setup installs per user, without administrator rights, and its changes (program files, right-click menu, "Open with" entries, `PATH`) are removed by the uninstaller.

## Verifying a download

From 0.1.12 the macOS app, dmg and command line tool are signed with a Developer ID ("Developer ID Application: Yash Bavadiya (YUM7LHFL47)") and notarized by Apple; `spctl -a -t open --context context:primary-signature -vv HatchZip-aarch64.dmg` shows `source=Notarized Developer ID`. The Windows files are not code-signed yet (signing through the SignPath Foundation is in progress), so Windows SmartScreen and a few antivirus engines that score unknown programs can warn about them. To check that any file is genuine:

- **Checksum:** every program and package in a release has a `.sha256` file next to it. Compare with `Get-FileHash <file>` in PowerShell, `sha256sum -c <file>.sha256` on Linux or `shasum -a 256 -c <file>.sha256` on macOS.
- **Build provenance:** every release file from 0.1.3 on has a signed attestation that it was built by this repository's release workflow from the release tag. Check it with `gh attestation verify <file> --repo xevrion/hatchzip`, and add `--signer-workflow xevrion/hatchzip/.github/workflows/release.yml --source-ref refs/tags/v<version>` to also require that workflow and that tag.
- **Software bill of materials:** from 0.2.1, each release has a CycloneDX SBOM of the command-line tool (`hatchzip-cli.cdx.json`) and of the desktop app (`hatchzip-gui.cdx.json`), listing every crate in it with its version and license, and covered by the same attestation.
- **No networking in the programs:** before a release is published, its Windows and macOS programs are checked to import no networking library or socket function ([no-network.py](.github/scripts/no-network.py)).
- **From source:** `cargo install hatchzip` builds the command-line tool from the published source.

[Verify your download](https://hatchzip.dev/verify.html) has the commands in full and the SHA-256 of every file in the latest release, each with a link to its VirusTotal report.

Dependencies are checked in CI against the RustSec advisory database, an allow list of licenses, and crates.io as the only source. The repository's practices are scored by [OpenSSF Scorecard](https://scorecard.dev/viewer/?uri=github.com/xevrion/hatchzip).

## Threat model

HatchZip opens archives downloaded from anywhere and writes their contents to disk, and it deletes the archive as it goes. A crafted archive is the main attack vector.

| Component | Exposure |
|---|---|
| Archive parsing and decompression | The `zip`, `sevenz-rust2` and `tar` crates, zlib-rs and UnRAR process untrusted input. |
| Output paths | Entry names decide where files are written. |
| Symlinks and permissions | Entries can carry symlinks and Unix mode bits. |
| Journal and saved tail | Plain files next to the archive, so they can arrive with a download. A resume uses them only when the user's profile records that archive and output folder; an output folder named again must also match the journal's. It acts only on the archive's own volumes and the output folder. |
| Files HatchZip creates | Each extracted file is first written as `<name>.hatchzip-part`, and the journal and saved tail through `<name>.tmp`. These are created only where nothing exists, never through a link. |
| Network | The extractor: none. Only the opt-in `hatchzip-updater`: one signed HTTPS file a day, and the installer when you click Update now. No telemetry or accounts. |

### In scope

- Writing any file outside the output folder, through `..` paths, absolute paths, symlinks or anything else.
- Writing through a link, or over an existing file, at a name HatchZip creates: a file's `.hatchzip-part` name, or the temporary file of the journal or the saved tail.
- Restoring setuid, setgid or sticky bits.
- An archive that makes HatchZip delete or truncate data it has not extracted and verified, including overlapping-entry tricks.
- An archive whose declared sizes let it write far more than the space check accounted for.
- Memory safety issues or code execution triggered by a crafted archive.
- A journal or saved tail delivered next to an archive that makes a resume touch anything outside the archive's own volumes and the output folder, or delete or replace a file in the output folder that the extraction did not write.
- A release file whose checksum or attestation does not match, or a dependency that opens network connections.
- The update helper accepting a feed or a download the release key did not sign, offering a version not newer than the one running, sending anything beyond its two requests, or installing while another HatchZip program runs.

### Out of scope

- Attacks that require running code as the same user, including editing the journal, the saved tail or the record of output folders in the user's profile while HatchZip runs.
- Disk exhaustion that the space check reports correctly before starting.
- Bugs in third-party decoders that do not affect HatchZip's own behavior; report those upstream.
- Antivirus detections of the unsigned release files on their own; see [Verify your download](https://hatchzip.dev/verify.html).
