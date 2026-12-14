# Roadmap

What HatchZip is working on and what comes after. This is a plan, not a promise: priorities follow what people run into, and anything that would weaken the crash-safety guarantee waits until it doesn't. Discussion happens in [issues](https://github.com/xevrion/hatchzip/issues); what has shipped is on the [releases page](https://github.com/xevrion/hatchzip/releases).

Updated 2026-12-15.

## In progress

- **Free solid 7z blocks that have a filter before LZMA2** (BCJ, ARM64, Delta) as they extract. Game archives usually have one, so today such a block is only freed once it is fully extracted. (#681)
- **Say what a crash does before the first in-place extraction**, and name the two passes in the progress. (#679)
- **A versioned JSON progress stream** for launchers and installers that run HatchZip. (#683)
- **Protect a packed ZIP with a password** (AES-256). (#685)
- **Signed Windows downloads** through the SignPath Foundation. (#678)
- **Drag files out of an archive on Linux.** (#705)
- **The Android app's first public test build**, then Google Play. (#117)
- **Android: extract RAR archives.** (#677)
- **Android: extract several archives in a queue.** (#699)

## Next

- **Android: Pack.** Pack a camera folder into a ZIP and remove each photo once it is safely in the archive, so a gallery larger than the free space can be packed. Design: [docs/android.md](docs/android.md#milestone-2-pack).
- **Android: extract into `Android/data` and `Android/obb`** through Shizuku, which the person installs and starts. Design: [docs/android.md](docs/android.md#milestone-2-androiddata-and-obb).
- **Pack to 7z.** (#619)

## Later

From [TODO.md](TODO.md) and the format notes:

- **Single-frame `.tar.zst` and single-block `.xz` in place**, by saving the decoder's state ([docs/formats.md](docs/formats.md)).
- **Pack one huge file in place**, and pack to zstd.
- **RAR hard links and file copies**, and solid RAR in place.
- **`.dmg` disk images**, kept while extracting at first ([docs/dmg.md](docs/dmg.md)).
- **The Windows 11 top-level right-click menu**, which needs a packaged shell extension.
- **Decide whether `--verify-first` becomes the default.**

## Not planned

- **Network features in HatchZip itself**: downloads, update checks, telemetry or accounts. HatchZip has no network code ([SECURITY.md](SECURITY.md)).
- **Ads**, in any build. (#659)
