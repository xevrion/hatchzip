# Fuzzing

These targets feed mutated archives to the parsers and decoders in `crates/core` with [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) and libFuzzer. Each input is written to a file in a temporary folder of its own per process, then taken through the read-only path of `hatchzip test`: `session::open` without write access, the space check's replay of every unit (`Job::space_needed`), the question whether the archive can be extracted in place (`Job::in_place_refusal`), the restart point report of `hatchzip check` for blocks of any size (`Job::block_restarts`), then `Job::verify`, which decodes every unit and writes nothing. Nothing is extracted, since extraction deletes its input.

An error is the expected result for a damaged archive. Only a panic, a crash, a hang or running out of memory is a finding.

## Running a target

cargo-fuzz needs a nightly toolchain:

```sh
rustup toolchain install nightly --profile minimal
cargo install cargo-fuzz --locked
```

From the repository root:

```sh
cargo +nightly fuzz run zip
cargo +nightly fuzz run zip -- -max_total_time=120 -max_len=262144 -timeout=60 -rss_limit_mb=4096
cargo +nightly fuzz run rar --features rar
```

The second line uses the limits the CI workflow (`.github/workflows/fuzz.yml`) uses. A finding is saved under `fuzz/artifacts/<target>/`, and running the target on that file alone reproduces it:

```sh
cargo +nightly fuzz run zip fuzz/artifacts/zip/crash-<hash>
```

New inputs that reach new code are added to `fuzz/corpus/<target>/` as the fuzzer runs. Only the seeds there are committed; the rest can be discarded with `git clean -f fuzz/corpus`.

## Targets

Each target writes its input under a fixed name. The format is still recognized from the content first, as for any archive, so the name matters where the content does not decide: a tar without the `ustar` magic, or a gzip stream that only its name says holds a tar. Each target keeps its own corpus, so mutations stay close to one format.

| Target | File name | Covers |
|---|---|---|
| `zip` | `a.zip` | The ZIP reader and its layout checks (central directory, duplicate names, overlapping entries, self-extractor stubs, ZIP64), and the zip crate's decoders: stored, deflate, deflate64, bzip2, LZMA, XZ and PPMd. |
| `sevenz` | `a.7z` | The 7z header parser and layout checks (block offsets, empty blocks, headers inside packed data), the LZMA2 chunk header walk behind `check`'s restart point report (`archive/lzma2.rs`), and the sevenz-rust2 decoders: LZMA, LZMA2, BCJ, deflate, bzip2, PPMd and zstd. |
| `tar` | `a.tar` | The tar reader: GNU long names, pax records and global headers, links, hard links listed before their file, and entries that run past the end of the file. |
| `targz` | `a.tar.gz` | The gzip header and member reader, the resumable deflate decoder and the tar parser that runs inside it, all of which `targz::open` drives over the whole stream while it opens. |
| `tarxz` | `a.tar.xz` | The xz container parser (`archive/xz.rs`: stream header and footer, the index, block headers and their filter chains, stream padding and concatenated streams), then the block walk in `archive/tarxz.rs` with its CRC-32 and CRC-64 checks, the lzma-rust2 LZMA2, BCJ and delta decoders and the tar parser. |
| `xz` | none | The xz container alone, with no tar behind it (`archive/xz.rs`, driven by `tarxz::fuzz_container`): the index, block headers and filter chains, stream padding and concatenated streams, the parse a resumed run makes from a block header with everything before it zeroed, then every block decoded through its LZMA2, BCJ or delta chain and checked. It also asserts the blocks tile each stream from its header to its index. Nothing is written to disk. |
| `tarzst` | `a.tar.zst` | The zstd frame walk in `archive/tarzst.rs` (frame headers, windows, dictionary IDs, block headers, checksum flags and skippable frames), then libzstd decoding one bounded frame at a time into the tar parser. |
| `tarbz2` | `a.tar.bz2` | The bzip2 block scan in `archive/tarbz2.rs`: block and end signatures at any bit offset, the trial decode that accepts a boundary, block and stream CRCs, concatenated streams, and the tar parser. |
| `salvage` | `a.zip` | `hatchzip extract --salvage` (`salvage.rs`): the scan for local headers from the front, ZIP64 local sizes, data descriptors found by their signature, stored and deflate decoding with the CRC-32 check, and the names it writes. Unlike the others it writes files, into a fresh `out` folder beside the input, and asserts nothing else appears there. |
| `sniff` | `archive` | Format detection from the content alone, then whichever reader it picks. |
| `names` | none | The ZIP name encoding detection (`archive/names.rs`): the input split at NUL bytes into an archive's names, those that are not UTF-8 scored as CP932, GBK, Big5, EUC-KR, CP866 and CP437. It asserts the choice is the same twice and in reverse order, then reads every name in each encoding and asserts no reading adds or drops a `/`, `.`, `:` or NUL byte or adds a `\`, which the folder test and `safe_path` rely on. Nothing is written to disk. |
| `journal` | `a.zip` and its progress files | The journal, saved index and folders file of an extraction cut short, read as a resume reads them without write access: `Journal::load`, the folders file, then `session::open`, which on a journal it accepts plans the rest of the run, which is then verified. It asserts a journal that does not load is never resumed or passed over for a fresh extraction, and that one that loads loads the same once saved. |
| `lzma2_restore` | none | An LZMA2 decoder restored from a snapshot by the patched lzma-rust2 (`vendor/lzma-rust2`): the input is a 4-byte little-endian snapshot length, the snapshot, then the stream from that point, decoded up to 4 MiB. Restoring may refuse and decoding may fail; it asserts every chunk boundary it reaches gives a snapshot that restores again. Nothing is written to disk. |
| `zstd_restore` | none | A zstd frame decoder restored from a snapshot by the patched ruzstd (`vendor/ruzstd`), with a window of 1 MiB at most: the input is a 4-byte little-endian snapshot length, the snapshot, then the frame from that point. Restoring may refuse and decoding may fail; neither may panic. At the first block boundary it reaches, it asserts a fresh snapshot restores, saves back to the same bytes, and decodes the next 256 KiB, the failure if any and the frame's checksum exactly as the decoder that went on. Nothing is written to disk. |
| `rar` | `a.rar` | The RAR 4 and RAR 5 header reader in `archive/rar.rs`, then UnRAR's decoding. Built only with `--features rar`, which compiles UnRAR's C++ source; CI compiles it with clang under AddressSanitizer and libFuzzer's coverage hooks (`CXXFLAGS` in fuzz.yml). |
| `rar_restore` | `restore.rar` | A RAR 5 decoder restored from a snapshot by the patched UnRAR (`vendor/unrar-ng-sys`), with a window of 1 MiB at most: the input is a 4-byte little-endian snapshot length, the snapshot, then the packed data of a file. A window is 256 KiB at least, more than an input may hold, so the bytes of it that an input leaves out repeat those it has. The target writes a solid archive of two files that both hold the data, and loads the snapshot in front of the first (`archive/rar/snapshot.rs`, `fuzz_restore`). Data in which a block after the first has no Huffman tables is passed over, since UnRAR's threads decode it with tables a snapshot does not hold. Loading may refuse and decoding may fail. If the first file decodes, it asserts the decoder's own snapshot loads, saves again to the same bytes, and decodes the second file as the decoder that went on. Built with `--features rar`, as `rar`. |

Every target writes a single volume, so split sets are not covered. Encrypted archives are opened without a password: their headers are read up to where a password is needed, and nothing is decrypted.

A journal input is three little-endian `u16` lengths, then the journal, the saved index and the folders file, with the archive in the rest. In the journal, `@DIR@` stands for the folder the input is written to, which differs per process, and `@TAIL_CRC@` and `@FOLDERS_CRC@` for the CRC-32 of the saved index and of the folders file, which a mutation would almost never get right.

## Limits

These keep the fuzzer from reporting a slow or large archive as a finding:

- Inputs over 256 KiB are skipped (`MAX_INPUT` in `src/lib.rs`). A compressed tar is decoded whole while it opens, before any size can be checked, and deflate expands at most about 1032 to 1, so this bounds that pass. Bzip2, xz and zstd have no such bound. Their compressed tars are also decoded whole while they open, and a bzip2 block of a few hundred bytes can hold tens of megabytes of one repeated byte, so an input made of many such blocks, each passing its CRC, could take longer than the timeout without anything being wrong. A timeout in `tarxz`, `tarzst` or `tarbz2` is read with that in mind: it is a finding only when the time is not explained by the size of what the input decodes to.
- `salvage` skips inputs over 16 KiB (`MAX_SALVAGE_INPUT`), since it writes what it decodes to disk and deflate expands about 1032 to 1.
- An archive that declares more than 16 MiB of output is opened and planned but not decoded. Every reader stops at the size its entries declare, so a few bytes that declare gigabytes cost nothing.
- `-rss_limit_mb=4096` sits just above the largest dictionary a 7z or ZIP archive can declare, which decoders allocate in one piece.

## Seeds

The seeds in `corpus/` are small archives of 16 KiB at most. The codec samples come from `crates/cli/tests/fixtures/codecs`, and the RAR seeds are single volumes from `crates/cli/tests/fixtures/rar`. The rest were written by Python 3.14's `zipfile`, `tarfile` and `zlib` modules, Info-ZIP 3.0, 7-Zip 25.01 (with uncompressed headers, so mutations reach the header parser rather than an LZMA stream around it), GNU tar 1.35 and pigz 2.8. `sevenz/lzma2-resets.7z` is from 7-Zip 26.05 (`-mhc=off -m0=lzma2:d=64k:c=64k -mmt=4`), which makes its one block restart the dictionary every 64 KiB of output.

The `tarxz`, `tarzst` and `tarbz2` seeds all hold `tar/gnutar.tar`, whole or cut in two at byte 3584, compressed by xz 5.8.4, zstd and pzstd 1.6.0 and bzip2 1.0.8. The xz seeds cover one block (`-T1`), 2 KiB blocks with and without sizes in their headers (`-T2` and `-T1` with `--block-size=2048`), each check type, the x86 BCJ and delta filters, and two streams with and without padding. The zstd seeds cover one frame, two frames, frames without a checksum, frames compressed from a pipe so the header names a window instead of a content size, `pzstd`'s skippable frame and a skippable frame at the end. `tarbz2/streams.tar.bz2` is an empty stream and one stream per half; the two `false-magic` seeds come from `crates/cli/tests/fixtures/tarbz2`. The `salvage` seeds, from Python 3.15's `zipfile`, are a whole ZIP with a folder, a stored and two deflated entries, the same ZIP cut at two thirds before its central directory, entries with ZIP64 local headers, and entries written with data descriptors. `sniff` has one seed of each under a name without an extension. The `names` seeds are names written in each encoding detection chooses from, CP437 names with accented letters, and a mix of those. The `journal` seeds were left by `hatchzip extract` stopped at a crash point (`HATCHZIP_CRASH_AT`, two entries a batch) on a small ZIP from Python 3.15's `zipfile`: after a batch was journaled, with and without `--keep-archive`, once every entry was out and only the folders were left, and after a batch of a ZIP whose names are CP932. The `xz` seeds, from xz 5.8.4 over the output of `seq 1 2000`, are one block (`-T1`), 2 KiB blocks (`--block-size=2048`), those two as streams each followed by stream padding, and the one-block file with a byte of its CRC-64 flipped. The `lzma2_restore` seeds were written by lzma-rust2 0.26.0's `Lzma2Writer` (4 KiB dictionary): two streams of word-like text joined where the first one's end byte was, each with a snapshot taken at the join, once with `lc=0 lp=0 pb=0` and once with `lc=1 lp=1 pb=2` and enough text before the join for the dictionary to wrap; and `continued`, 2 MiB of zeros and a short tail, with the snapshot taken where the first chunk ends at LZMA2's 2 MiB limit, so the next chunk (`0x80`) decodes with the restored probabilities and dictionary rather than resetting them. The `zstd_restore` seeds are frames from the zstd crate (libzstd 1.5) with a 1 KiB window, so every block is 1 KiB at most, each with a snapshot taken by the patched ruzstd a few blocks in: 12 KB of word-like text at levels 1 and 19, whose blocks reuse the previous block's Huffman table and sequence tables, and 40 KB of text, random bytes and zeros at level 3, with an RLE block. `overflowing-input-counter` is a finding kept as a regression case: a snapshot whose input counter was 256 short of `u64::MAX`, which the next block header pushed past it before restore held the counters to what the blocks could have made. The `rar_restore` seeds are written by the ignored test `write_fuzz_seeds` in `crates/core/src/archive/rar/snapshot.rs`: snapshots of the decoder in front of three files of `rar5-solid-one`, their windows cut to 4 KiB, two before the window was full and one after it wrapped, each with the file's own data, and one with a block of random bits that brings no Huffman tables, so the snapshot's are used.
