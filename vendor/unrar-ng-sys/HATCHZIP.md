# unrar-ng-sys 0.7.7, modified for HatchZip

This is [unrar-ng-sys](https://crates.io/crates/unrar-ng-sys) 0.7.7 as
published on crates.io (UnRAR 7.21 beta 1), with one change: UnRAR can read
an archive volume from a descriptor the caller already holds. The workspace
uses it through `[patch.crates-io]` in the root `Cargo.toml`, so every build
of HatchZip with the `rar` feature compiles this copy.

Android's document storage gives the app a descriptor for a picked file and
no path it may open, and UnRAR opens volumes only by name.
`docs/android.md` ("RAR") has the reasoning and the alternatives.

## The change

- `vendor/unrar/dll.hpp`: the callback message `UCM_OPENHELDW` (200) and the
  name prefix `RAR_HELD_PREFIX` (`"\x01held\x01/"`).
- `vendor/unrar/archive.cpp`: `Archive::Open`, through which UnRAR opens
  every volume (the first, each next one it names itself, and a reopen after
  a missing volume), asks the callback for a name that starts with the
  prefix. A callback that answers 1 hands over a descriptor or -1; any other
  answer opens the name as a path, as before.
- `vendor/unrar/file.hpp`, `vendor/unrar/file.cpp`: `File::OpenHeld` takes
  over the descriptor as `File::Open` would have opened the name, at offset
  0.
- The Rust bindings are unchanged: `hatchzip-core` defines the message and
  the prefix itself, so it still builds against the published crate.
- `build.rs`: on Android, no `libpthread` (bionic has none) and the NDK's
  static libc++ linked in.

All of it is under `_UNIX` and `RARDLL`. No name a desktop build passes
starts with the prefix, so the desktop opens volumes exactly as before.

UnRAR names each later volume itself from the one before (`NextVolumeName`),
so `\x01held\x01/game.part1.rar` becomes `\x01held\x01/game.part2.rar` and
the callback answers with that volume's descriptor, by its file name.

## Updating

1. Copy the new version from the cargo registry over this folder.
2. Apply `hatchzip.patch` (`git apply --directory=vendor/unrar-ng-sys
   vendor/unrar-ng-sys/hatchzip.patch`) and fix what no longer applies.
3. Update the version in the root `Cargo.toml` (`=x.y.z` in
   `crates/core/Cargo.toml`), `LICENSE-UNRAR` if `license.txt` changed, and
   the hash in `deny.toml`.
4. Regenerate the patch with `git diff` against the pristine copy.

The descriptor hook is small enough to offer upstream to unrar-ng-sys; if it
is taken, this folder and the `[patch.crates-io]` entry go.

## License

The UnRAR source is under the UnRAR license (`vendor/unrar/license.txt`,
`LICENSE-UNRAR` at the root). Its second paragraph allows distributing
modified source on these terms, which is why every modified UnRAR file
carries it in a comment:

> UnRAR source code may be used in any software to handle
> RAR archives without limitations free of charge, but cannot be
> used to develop RAR (WinRAR) compatible archiver and to
> re-create RAR compression algorithm, which is proprietary.
> Distribution of modified UnRAR source code in separate form
> or as a part of other software is permitted, provided that
> full text of this paragraph, starting from "UnRAR source code"
> words, is included in license, or in documentation if license
> is not available, and in source code comments of resulting package.

The Rust bindings stay under MIT or Apache-2.0, as published.
