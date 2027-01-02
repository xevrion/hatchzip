# lzma-rust2 0.26.0, modified for HatchZip

This is [lzma-rust2](https://crates.io/crates/lzma-rust2) 0.26.0 as
published on crates.io, with two changes. An `Lzma2Reader` can be saved
between two chunks and restored later. The single-threaded LZMA2 writer
also respects exact chunk boundaries. The workspace uses it through
`[patch.crates-io]` in the root `Cargo.toml` (and in `fuzz/Cargo.toml`), so
every build of HatchZip from this repository compiles this copy.

A `.tar.xz` written on one thread (`xz -T1`, or xz before 5.4) is one xz
block, which today has no point to resume from but its start, so it is
refused for in-place extraction. Restoring the decoder inside the block is
what lets it be freed as it extracts. `docs/how-it-works.md` ("Inside one xz
block or zstd frame") has the design and the measurements.

## Encoder chunk boundaries

`src/enc/lzma2_writer.rs` limits input to the remaining space in the
current chunk, including pending lookahead. The first stored packet
already resets the dictionary, so a later compressed packet must keep
that dictionary. The pack tests compare the result with the parallel
writer and decode a chunk that starts with incompressible bytes.

## Decoder snapshots

- `src/lzma2_reader/snapshot.rs`: `Lzma2Reader::chunk_remaining`,
  `at_chunk_boundary`, `snapshot` and `restore`, and the snapshot format.
  Every LZMA chunk starts its range coder afresh, so between two chunks the
  state is the dictionary ring (`buf[..full]` and `pos`), the LZMA state
  (probabilities, state machine, repeat distances), the properties byte and
  the two flags `need_dict_reset` and `need_props`. `restore` checks
  everything it reads (sizes, the state, every probability below 2048, which
  the range decoder relies on) and returns an error, never panics.
- `src/lzma2_reader.rs`: a `failed` flag, set when a read returns an error,
  so `at_chunk_boundary` is false once a chunk header was read only in part.
  `read` itself moved unchanged into `read_chunks`, which `read` wraps.
- `src/range_dec.rs`: `tail_byte` and `set_tail_byte`. A chunk's payload
  is read into the end of a reused 64 KiB buffer, and a read past the payload
  is clamped to the buffer's last byte, which after a chunk with an empty
  payload is the previous chunk's. The snapshot carries that byte, so a
  restored reader decodes even such a damaged chunk as the original would.
- `src/decoder.rs`, `src/lz/lz_decoder.rs`, `src/state.rs`: saving and
  loading the private fields of `LzmaDecoder`, `LzDecoder` and `State`. A
  ring standing at its very end (only a full-size preset dictionary leaves
  one, before the first read) is saved at position 0, where the next flush
  would put it.
- `Cargo.toml` and `build.rs`: `links = "lzma_rust2_snapshot"` and a build
  script that sets the metadata `api=1`. `crates/core/build.rs` turns
  `cfg(lzma_snapshot)` on only when it sees it, so a build against the
  crates.io copy, as `cargo install` makes, leaves the snapshot code out and
  refuses a one-block `.tar.xz` in place as before. CI builds the core that
  way too (`check` in `.github/workflows/ci.yml`).

Nothing in the decoding path changes beyond setting `failed`: a reader
that is never saved or restored decodes exactly as the published crate.

The tests are in `crates/core/src/archive/lzma2_snapshot_tests.rs`, since
this folder is not a member of the workspace: they restore at every chunk
boundary of streams with several presets, dictionary sizes and `lc`/`lp`/`pb`
settings, before the first chunk, across a dictionary reset and with a
full-size preset dictionary, take none after a failed read, and refuse
damaged snapshots; `archive::the_workspace_builds_the_patched_lzma_rust2`
fails if the build script stops seeing this copy. The `lzma2_restore` fuzz
target feeds restore damaged snapshots and streams, and at the first chunk
boundary it reaches requires a reader restored there to decode exactly as
the one that went on.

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
