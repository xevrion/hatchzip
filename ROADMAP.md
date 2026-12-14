# Roadmap

What HatchZip is working on and what comes after. This is a plan, not a promise: priorities follow what people run into, and anything that would weaken the crash-safety guarantee waits until it doesn't. Discussion happens in [issues](https://github.com/xevrion/hatchzip/issues); what has shipped is in [CHANGELOG.md](CHANGELOG.md).

Updated 2026-12-15.

## In progress

- **Free solid 7z blocks that have a filter before LZMA2** (BCJ, ARM64, Delta) as they extract. Game archives usually have one, so today such a block is only freed once it is fully extracted. (#681)
- **Say what a crash does before the first in-place extraction**, and name the two passes in the progress. (#679)
- **A versioned JSON progress stream** for launchers and installers that run HatchZip. (#683)
- **Protect a packed ZIP with a password** (AES-256). (#685)
- **Signed Windows downloads** through the SignPath Foundation.
- **The Android app's first public test build**, then Google Play. (#117)
- **Android: extract RAR archives.** (#677)

## Next

- **Android: Pack.** Pack a camera folder into a ZIP and remove each photo once it is safely in the archive, so a gallery larger than the free space can be packed. Design: [docs/android.md](docs/android.md#milestone-2-pack).
- **Android: extract into `Android/data` and `Android/obb`** through Shizuku, which the person installs and starts. Design: [docs/android.md](docs/android.md#milestone-2-androiddata-and-obb).
- **Android: a queue** for extracting several archives one after another.
- **Faster ZIP and non-solid 7z:** decode the entries of a batch on several threads.
- **Pack to 7z.** (#619)

## Later

- **Single-frame `.tar.zst` and single-block `.xz` in place**, and LZMA blocks without restart points, by saving the decoder's state.
- **An opt-in password list** kept in the system's keychain, still checked on one file before anything is removed.
- **Drag entries out of the app on Linux.**
- **The Windows 11 top-level right-click menu**, which needs a signed package.
- **Start a split set while its later parts are still downloading.**
- **More formats:** squashfs and WIM/ESD.

## Not planned

- **Network features in HatchZip itself**: downloads, update checks, telemetry or accounts. HatchZip stays a local tool with no network code.
- **Ads**, in any build.
- **Repack installer formats** such as FreeArc's, which are an installer's own logic rather than an archive format.
- **Repairing archives** from PAR2 files or RAR recovery records.
- **Extracting and deleting archives unattended**, such as watching a downloads folder.
