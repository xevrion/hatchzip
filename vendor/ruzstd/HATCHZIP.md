# ruzstd 0.9.1, modified for HatchZip

This is [ruzstd](https://crates.io/crates/ruzstd) 0.9.1 as published on
crates.io, with one addition: a `FrameDecoder` can be saved between two
blocks and restored later. The workspace uses it through `[patch.crates-io]`
in the root `Cargo.toml` (and in `fuzz/Cargo.toml`), so every build of
HatchZip from this repository compiles this copy.

The `zstd` CLI writes one frame however many threads it uses, so most
`.tar.zst` files have no point to resume from but their start and are refused
for in-place extraction. Restoring the decoder inside the frame is what lets
it be freed as it extracts. `docs/how-it-works.md` ("Inside one xz block or
zstd frame") has the design and the measurements.

## The change

- `src/decoding/frame_decoder/snapshot.rs`: `FrameDecoder::can_snapshot`,
  `snapshot` and `restore`, `SnapshotError`, and the snapshot format.
  Between two blocks the decoder's state is the frame header, the window of
  output the next blocks may copy from, the three repeat offsets, the Huffman
  table a treeless literals section reuses, the three FSE tables (or RLE
  symbols) a repeat mode reuses, and the block, input and output counters.
  A snapshot is taken only once everything past the window is read out, so
  the window held is the output not yet handed out. `restore` checks
  everything it reads (the header parses and names no dictionary, the window
  is within the limit it is given, the counters fit together and stay far
  from overflowing (at most 2^40 blocks, the input and output no more than
  those blocks could hold, the output no more than the header's content
  size), no repeat offset is 0 or past the window, each FSE table has an
  accuracy log from 5 to its maximum and probabilities of -1 or more that
  sum to its size, the Huffman table has at most 255 weights and builds, RLE
  symbols are in range, the window held is no larger than the window) and returns an error, never panics.
- `src/decoding/frame_decoder.rs`: a `failed` flag, set when `reset`,
  `decode_blocks` or `decode_from_to` returns an error, so no snapshot is
  taken from a decoder left part way into a block. Those three moved
  unchanged into `*_inner` functions they wrap. The frame header's bytes are
  recorded as `reset` reads them, since the archive's copy may be freed by
  the time a snapshot is restored.
- `src/decoding/decode_buffer.rs`, `src/fse/fse_decoder.rs`,
  `src/huff0/huff0_decoder.rs`: saving and loading the private fields of
  `DecodeBuffer`, `FSETable` and `HuffmanTable`. The tables are saved as what
  they are built from (probabilities, weights) and rebuilt on load.
- `src/decoding/mod.rs`: `frame_decoder` is visible to the crate, for the
  snapshot reader the tables load from, and `SnapshotError` is exported.
- `Cargo.toml` and `build.rs`: `links = "ruzstd_snapshot"` and a build
  script that sets the metadata `api=1`. `crates/core/build.rs` turns
  `cfg(zstd_snapshot)` on only when it sees it, so a build against the
  crates.io copy, as `cargo install` makes, leaves the snapshot code out and
  refuses a one-frame `.tar.zst` in place as before. CI builds the core that
  way too (`check` in `.github/workflows/ci.yml`).

Nothing in the decoding path changes beyond setting `failed` and recording
the header: a decoder that is never saved or restored decodes exactly as the
published crate. ruzstd's own output counter leaves out raw and RLE blocks;
it only decides when a match may reach into a dictionary, and is carried as
it is.

HatchZip builds it without the `hash` feature: the frame's XXH64 is computed
in `hatchzip-core`, whose state a resume point can carry.

The tests are in `crates/core/src/archive/zstd_snapshot_tests.rs`, since
this folder is not a member of the workspace: they restore at every block
boundary of frames from levels -5 to 19 with several windows, raw and RLE
blocks, treeless literals and every sequence table mode among them, a
single-segment frame and an empty one, decode to the end and compare, take
none after a failed read, and refuse damaged snapshots;
`archive::the_workspace_builds_the_patched_ruzstd` fails if the build
script stops seeing this copy. The `zstd_restore` fuzz target feeds restore
damaged snapshots and frames, and at the first block boundary it reaches
requires a decoder restored there to decode exactly as the one that went on.

## Updating

1. Copy the new version from the cargo registry over this folder (the
   `.crate` unpacked as it is, every file byte for byte; `.gitattributes`
   keeps git from rewriting line endings here).
2. Apply `hatchzip.patch` (`git apply --directory=vendor/ruzstd
   vendor/ruzstd/hatchzip.patch`) and fix what no longer applies.
3. Update the exact version in `crates/core/Cargo.toml` and in
   `fuzz/Cargo.toml`.
4. Regenerate the patch with `git diff --relative=vendor/ruzstd` against the
   commit that copied the published crate.
5. Keep the snapshot format (`HZS1`) loadable. A run stopped by the build
   before the update resumes with the one after it, from a snapshot file the
   old copy wrote. If the update changes what a decoder holds between blocks
   (a new table, a counter that now means something else), `restore` must
   still load `HZS1` into a decoder that decodes exactly as the old one
   would. Otherwise the format gets a new magic and the journal a new
   version (`journal::INSIDE_POINT_VERSION`), so the new build refuses the
   old point instead of misreading it. `zstd_snapshot_tests.rs` restores
   only what the same build saved, so it does not catch this: restore a
   snapshot the old build wrote.

## License

MIT, as published (`LICENSE`). The changes are under the same license.
