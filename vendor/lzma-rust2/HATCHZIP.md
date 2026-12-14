# lzma-rust2 0.26.0, modified for HatchZip

This is [lzma-rust2](https://crates.io/crates/lzma-rust2) 0.26.0 as
published on crates.io, with one addition: an `Lzma2Reader` can be saved
between two chunks and restored later. The workspace uses it through
`[patch.crates-io]` in the root `Cargo.toml` (and in `fuzz/Cargo.toml`), so
every build of HatchZip from this repository compiles this copy.

A `.tar.xz` written on one thread (`xz -T1`, or xz before 5.4) is one xz
block, which today has no point to resume from but its start, so it is
refused for in-place extraction. Restoring the decoder inside the block is
what lets it be freed as it extracts. `docs/how-it-works.md` ("Inside one xz
block or zstd frame") has the design and the measurements.

## The change

- `src/lzma2_reader/snapshot.rs`: `Lzma2Reader::chunk_remaining`,
  `at_chunk_boundary`, `snapshot` and `restore`, and the snapshot format.
  Every LZMA chunk starts its range coder afresh, so between two chunks the
  state is the dictionary ring (`buf[..full]` and `pos`), the LZMA state
  (probabilities, state machine, repeat distances), the properties byte and
  the two flags `need_dict_reset` and `need_props`. `restore` checks
  everything it reads (sizes, the state, every probability below 2048, which
  the range decoder relies on) and returns an error, never panics.
- `src/decoder.rs`, `src/lz/lz_decoder.rs`, `src/state.rs`: saving and
  loading the private fields of `LzmaDecoder`, `LzDecoder` and `State`.
- `Cargo.toml` and `build.rs`: `links = "lzma_rust2_snapshot"` and a build
  script that sets the metadata `api=1`. `crates/core/build.rs` turns
  `cfg(lzma_snapshot)` on only when it sees it, so a build against the
  crates.io copy, as `cargo install` makes, leaves the snapshot code out and
  refuses a one-block `.tar.xz` in place as before. CI builds the core that
  way too (`check` in `.github/workflows/ci.yml`).

Nothing in the decoding path changes: a reader that is never saved or
restored runs the same code as the published crate.

The tests are in `crates/core/src/archive/lzma2_snapshot_tests.rs`, since
this folder is not a member of the workspace: they restore at every chunk
boundary of streams with several presets, dictionary sizes and `lc`/`lp`/`pb`
settings, across a dictionary reset, and refuse damaged snapshots. The
`lzma2_restore` fuzz target feeds restore damaged snapshots and streams.

## Updating

1. Copy the new version from the cargo registry over this folder (the
   `.crate` unpacked as it is, every file byte for byte; `.gitattributes`
   keeps git from rewriting line endings here).
2. Apply `hatchzip.patch` (`git apply --directory=vendor/lzma-rust2
   vendor/lzma-rust2/hatchzip.patch`) and fix what no longer applies.
3. Update the exact version in `crates/core/Cargo.toml`, both its
   dependency and its dev-dependency, and in `fuzz/Cargo.toml`.
4. Regenerate the patch with `git diff --relative=vendor/lzma-rust2` against
   the commit that copied the published crate.

The snapshot API is small enough to offer upstream; if lzma-rust2 takes it,
this folder and the `[patch.crates-io]` entries go, and `crates/core/build.rs`
keys on the published version instead.

## License

Apache-2.0, as published (`LICENSE`). The changes are under the same
license.
