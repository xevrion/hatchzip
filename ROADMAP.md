# Roadmap

What HatchZip is working on and what comes after. This is a plan, not a promise: priorities follow what people run into, and anything that would weaken the crash-safety guarantee waits until it doesn't. Discussion happens in [issues](https://github.com/xevrion/hatchzip/issues); what has shipped is on the [releases page](https://github.com/xevrion/hatchzip/releases).

Updated 2026-12-30.

## Done, coming in the next release

- **Mac disk images** (`.dmg`) with HFS+ or APFS volumes, extracted with `--keep-archive`.
- **Windows 11 right-click menu** for archives and folders in signed installers and the Microsoft Store app.
- **Solid 7z blocks with a filter before LZMA2** (BCJ, ARM64, Delta), as many game archives have, are freed as they extract. (#681)
- **Single-frame `.tar.zst` and single-block `.tar.xz` in place**, by saving the decoder's state. (#738, #704)
- **Password-protected ZIPs** (AES-256) from `hatchzip pack`, and **7z output** on the command line. (#685, #790)
- **A versioned JSON progress stream** for launchers and installers that run HatchZip. (#683)
- **Quick Look on macOS**: press Space on an archive in Finder to see what is in it and whether it fits. (#802)
- **Opt-in updates** through a separate signed helper. (#766)
- **`hatchzip convert`**: turn an archive into a ZIP without room for both. (#796)
- **Pack several files and folders** into one archive. (#821)
- **`hatchzip cleanup`**: find archives that are already extracted, compare every file byte for byte, and only then offer to remove the archive. (#824)
- **Compress one file into a `.zst`** with `hatchzip pack --keep-source --format zst`. (#889)

## In progress

- **A redesigned desktop app**, starting with the new start screen. (#800)
- **Solid RAR in place**, by saving the decoder's state as for xz and zstd.
- **Pack one huge file in place**, freeing its start as it is compressed.
- **Signed Windows downloads** through the SignPath Foundation. (#678)
- **The Android app's first public test build**, then Google Play. (#117)

## Next

- **Android: Pack.** Pack a camera folder into a ZIP and remove each photo once it is safely in the archive, so a gallery larger than the free space can be packed. Design: [docs/android.md](docs/android.md#milestone-2-pack).
- **Android: extract into `Android/data` and `Android/obb`** through Shizuku, which the person installs and starts. Design: [docs/android.md](docs/android.md#milestone-2-androiddata-and-obb).

## Later

From [TODO.md](TODO.md) and the format notes:

- **RAR hard links and file copies.**
- **Decide whether `--verify-first` becomes the default.**

## Not planned

- **Network features in the extractor**: downloads, telemetry or accounts. The engine, the command line and the desktop app have no network code; update checks are opt-in and made by a separate program ([SECURITY.md](SECURITY.md)).
- **Ads**, in any build. (#659)
