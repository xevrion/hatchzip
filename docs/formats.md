# Format notes

Research for the formats after ZIP, checked against crate sources and against real archives made with zstd 1.5.7, xz 5.8.2 and 5.8.4, 7-Zip 25.01, 7-Zip ZS 25.01, gzip and pigz. Anything marked unverified has not been tested.

## The general problem

ZIP is easy because every entry decompresses on its own. Solid formats compress everything as one stream, so the archive must be read from the front, and the consumed front must be freed with hole punching. If HatchZip crashes after punching, the decoder state that was needed to continue is gone with it.

The answer is a **resume point**: a saved state from which decoding can restart at a known compressed offset. HatchZip may only punch up to the last durable resume point. A resume point records:

- the compressed offset
- the decoder state
- the uncompressed offset
- the tar parser state (current entry, bytes left in it)
- the length of each open output file
- the running checksum state

The protocol: flush the outputs, write and flush the journal, then punch up to the point just made durable. **Done** for single files stored or deflated in ZIP and for tar entries ([How it works](how-it-works.md#freeing-space-inside-a-large-file)); the deflate decoder state is the bit position plus the last 32 KiB of output, read back from the flushed output file instead of stored in the journal. **Done** for `.tar.gz` as well ([How it works](how-it-works.md#compressed-tar)), where the 32 KiB window spans tar headers and several files, so it is stored in the journal. **Done** for `.tar.xz` too: an xz block borrows nothing from before it, so a point at a block header needs no window, only the block's index. **Done** for `.tar.zst`: a frame start needs no window either, so a point is the frame offset plus the tar state, and the frames behind it are punched away.

## Per format

| Format | Restart granularity available | Crate | Work needed |
|---|---|---|---|
| 7z | **Done** (`crates/core/src/archive/sevenz.rs`). Per folder (solid block), truncating from the end like ZIP. Inside a folder, only at LZMA2 full-reset chunks. Decodes stored data, LZMA, LZMA2, bzip2, Deflate, PPMd, Zstandard, LZ4 and Brotli, the BCJ, BCJ2, ARM64, ARM, ARM Thumb, PowerPC, IA-64, SPARC, RISC-V and Delta filters, and AES-256 encryption (`coder_supported`, with the default cargo features); any other coder is refused before extraction starts, since finding it while decoding would come after the blocks behind it were freed. | `sevenz-rust2` (Apache-2.0): `BlockDecoder` decodes one folder from our own `Read + Seek`; pack positions and sizes are public. | A large LZMA2 block with restart points frees space while it is extracted, decoded by our own `sevenz_walk.rs`. Blocks with a filter (BCJ, ARM64, Delta) or AES in front of LZMA2, LZMA, BCJ2 and PPMd blocks, and LZMA2 written in one piece (7-Zip on 1 to 3 threads) are still freed whole; see [7z solid blocks](#7z-solid-blocks). |
| Split archives | **Done** (`crates/core/src/archive/storage.rs`) for byte splits. | n/a | `.7z.001` and `.zip.001` are byte splits of one archive. |
| Native split ZIP (`.z01`, ..., `.zip`) | **Done** (`crates/core/src/archive/zip.rs`, naming in `storage.rs`). Per entry, as for any ZIP; a part is deleted once the cut falls before it. | `zip` 9 refuses an end record whose disk differs from the central directory's disk and a ZIP64 locator with more than one disk, and otherwise reads offsets relative to a part as offsets in one file. So HatchZip parses the end records and central directory itself and gives the crate the same index rewritten for the joined parts, as if they were one file. | See [How it works](how-it-works.md#native-split-zip). Not tested with sets from WinZip or WinRAR; Info-ZIP's naming past `.z99` (`.z100`) and its offset convention (counted from the start of each part file, the split marker in `.z01` included) are what the Info-ZIP tests check on CI. |
| tar | **Done** (`crates/core/src/archive/tar.rs`) for uncompressed tar, per entry. | `tar` (MIT or Apache) | |
| `.tar.gz`, `.tgz` | **Done** (`crates/core/src/archive/targz.rs`, gzip framing in `resumable.rs`). Any deflate block boundary, plus the start of every gzip member. Multi-member files (`bgzip`, `pigz -i`, concatenated `.gz`) work; every member's CRC-32 and ISIZE are checked. | `libz-rs-sys` (Zlib license) exports `inflatePrime`, `inflateSetDictionary`, `inflateGetDictionary` and `Z_BLOCK`. The safe `zlib-rs` API does not expose them. | Done. Tested with archives from GNU tar 1.35 with gzip 1.13 (levels 1 and 6), pigz with and without `-i`, and flate2. |
| `.tar.bz2`, `.tbz2`, `.tbz` | **Done** (`crates/core/src/archive/tarbz2.rs`). Every CRC-checked block boundary and byte-aligned stream start, including concatenated streams. | `bzip2` 0.6.1 (MIT or Apache), with the pure Rust `libbz2-rs-sys` backend already used by sevenz-rust2. | Done. Block CRCs and every combined stream CRC are verified before extraction. Corruption, truncation, nonzero padding and trailing data are refused before extraction. A bzip2 file without a tar extracts as one file; see [Single compressed files](#single-compressed-files). |
| `.tar.xz` | **Done** (`crates/core/src/archive/tarxz.rs`, container in `xz.rs`). A point is the start of an xz block; xz's multithreaded default writes a block every three dictionaries of output, `-T1` writes one, which is refused in place. Every block's CRC-32, CRC-64 or SHA-256 (`--check=sha256`) is checked. The container is parsed from its end (footer, index, block headers) and blocks already punched away are trusted only for the extents the index records. Unknown checks, unknown filters, concatenated streams and LZMA2 dictionaries over 1 GiB are refused. An unchecked stream (`--check=none`) is refused for in-place extraction, since damage inside a block could not be caught before its bytes are freed. | `lzma-rust2` 0.26.0 (Apache-2.0, pure Rust): `Lzma2Reader` and the `BcjReader`/`DeltaReader` filters, one fresh chain per block. | Done for multi-block files. Restarting inside a block would need the decoder state `lzma-rust2` keeps private, so a single-block file is extracted only while the archive is kept. |
| `.tar.zst` | **Done** (`crates/core/src/archive/tarzst.rs`). A point is the start of a zstd frame; each frame's XXH64 is verified before the frame behind it is freed. Skippable frames are skipped, including `pzstd`'s before every frame and the seekable format's table. The `zstd` CLI writes one frame even with `-T0`, so a single-frame file is refused in place and extracts with `--keep-archive`. Refused before anything is touched: dictionaries, windows over 1 GiB. Frames without a checksum are refused in place, as xz's `--check=none` is. | `zstd` 0.14 (BSD-3-Clause, libzstd; already in the tree through sevenz-rust2), one bounded frame at a time. The container is parsed here, since the frame extents and checksum flag are not exposed. | Done for multi-frame files. Restarting inside a frame needs the decoder state libzstd keeps private, so the usual single frame is extracted only while the archive is kept. |
| RAR | **Done** (`crates/core/src/archive/rar.rs`) per file, for archives that are not solid, behind the `rar` cargo feature. Files follow one another with their headers inline, as in tar, so the archive is truncated behind each committed file and a volume goes once every file reaching into it is out. The headers are read in Rust, and decrypted there for archives with encrypted file names (`-hp`); UnRAR only decodes. A stored file that lies whole in one volume is streamed like a tar entry, with resume points anywhere. Inside a compressed file there is no resume point: UnRAR can't save its decoder's state. | `unrar-ng-sys` 0.7.7 (MIT or Apache) builds UnRAR 7.21 beta 1 from source (its `version.hpp`), under its own freeware license (see below). It replaced `unrar_sys` 0.5.8 (UnRAR 7.01), whose structs are declared `repr(C)` while UnRAR's are packed, so every field after the first pointer sat at the wrong offset. The safe `unrar` crates read a file into memory or onto disk and have no data callback, so the engine would need a second copy of every file. `rars` (Apache-2.0, pure Rust, takes `Read + Seek`) is new and its own README asks for more testing. | Solid RAR is extracted only while the archive is kept. The desktop app can pick missing volumes from other folders or drives. If in-place extraction is available, the space plan counts only the space freed on the destination drive. Symbolic links are extracted, made at the end as tar's are, and a link whose target can't be made on this system is refused before anything is touched (`refuse_bad_links`). Refused before anything is touched (`refuse_unsupported`): hard links, junctions, file references (file copies), Windows links to an absolute path, and RAR 4 links that are encrypted, split across volumes, empty, over 64 KiB or without a CRC-32. `restore` takes the password of an archive with encrypted file names, which it needs to list what is left and to write a new end of archive header encrypted like the others. |

## ZIP entry names

A ZIP name is UTF-8 when its entry sets the language encoding flag (general purpose bit 11), or carries an Info-ZIP Unicode Path field (0x7075) whose CRC-32 matches the name; the `zip` crate applies that field itself, and HatchZip takes its result as UTF-8. A name without either is in whatever code page the system that made the archive used: Windows Explorer and WinRAR write the ANSI or OEM code page, so CP932 on Japanese Windows, CP936 (GBK) on Simplified Chinese, CP950 (Big5) on Traditional Chinese, CP949 (EUC-KR with UHC) on Korean and CP866 on Russian. The `zip` crate reads every such name as CP437, so `日本語.txt` comes out as mojibake. NanaZip ([#70](https://github.com/M2Team/NanaZip/issues/70), [#325](https://github.com/M2Team/NanaZip/issues/325)) and Keka ([#1796](https://github.com/aonez/Keka/issues/1796)) users report the same problem.

`crates/core/src/archive/names.rs` reads the raw bytes of every name that is neither flagged nor valid UTF-8 (a name that happens to be valid UTF-8 stays UTF-8, as before) and picks one encoding for the whole archive:

1. `--name-encoding` if given, or, on a resume, what the journal records.
2. Otherwise each of CP932, GBK, Big5, EUC-KR and CP866 decodes every such name strictly; one that fails on any name is out. Each character outside ASCII scores by where its bytes lie in that encoding: everyday characters (kana, JIS level 1 kanji, GB2312, Big5's frequent hanzi, KS X 1001 hangul, Russian letters in words of their own) count 1, rarer ones (JIS level 2, Big5's less frequent hanzi, hanja, half-width katakana) count half, and the rest (extensions, user-defined areas, box drawing) nothing. CP437 scores accented letters in words that are mostly ASCII.
3. The best one is chosen when it averages at least 0.75 over at least two characters, leads CP437 by 0.25, and leads every other candidate by 0.15. Korean names fall in rows that GBK and Big5 fill with common hanzi, so when only those three are close, EUC-KR is chosen if the names make at least three hangul syllables, half of them among a list of frequent ones. Anything else keeps CP437.

CP1251 is not detected: every byte is a letter in it and in CP866, and Cyrillic in one reads as letters in the other. It is available with `--name-encoding`, and so is `utf-8`, which turns bytes that are not UTF-8 into U+FFFD.

A decoded name goes through HatchZip's own path rules (`safe_path` and `platform::name_problem`), not the crate's, which never saw it, and a folder is told by its decoded trailing `/`: in CP932 and Big5 the byte `\` is also the second byte of characters such as `表`, which the crate would take for a folder separator. A journal records the encoding when it is not CP437 (`names`, journal version 14), so a resume reads every name the way the run began; see [How it works](how-it-works.md#the-journal).

## Damaged entries

What `--skip-damaged` does for each format ([How it works](how-it-works.md#damaged-entries) has the rules and the order). "Saved" means the bytes that decoded are kept as `<name>.damaged`; the entry is never written under its own name.

| Archive | With `--skip-damaged` | What is saved, and what is lost |
|---|---|---|
| ZIP, self-extracting ZIP, `.zip.001` sets, native split ZIP: entries stored or deflated | Supported, each entry on its own | A failed CRC-32: every byte, of which some are wrong. A deflate stream that stops decoding: the bytes before that point. Every other entry is extracted whole. The same for an entry large enough to be streamed, part of whose archive bytes are freed before the damage is met; such an entry is decoded a second time from its last resume point only, and its line in the list says from which byte |
| ZIP entries in another method (bzip2, zstd, LZMA, XZ, Deflate64, PPMd) | Never taken for damaged | The run stops at the entry, as without the flag: these decoders can refuse valid data, such as a zstd window larger than they allow, and that reads like damage |
| 7z, one file to a block, in LZMA, LZMA2, bzip2, Deflate, PPMd or stored, with or without BCJ and Delta filters | Supported | What decoded of the damaged file: every byte when only its CRC-32 fails. Every other file is extracted whole. A decoder failure in the read that ends the file stops the run instead, with nothing removed |
| 7z, solid blocks in those methods, every file with a CRC-32 of its own | Supported, per block | A file that decodes to its end and fails its CRC-32 is saved whole, and the block is decoded on: every file after it is extracted and judged by its own CRC-32, as 7-Zip does. Where the block's decoder fails, the files before that point are extracted whole, the file it failed in is saved as far as it decoded (to within a kilobyte), and the files after it in that block are lost, with nothing saved. A decoder failure in the read that ends a file, or after the block's last file is out, is not taken for damage and stops the run with nothing removed: the file may be whole, and 7-Zip writes it whole. Other blocks are not affected. Each block is decoded on one thread while damage is gone past |
| 7z solid blocks with a file that has no CRC-32 of its own | Never taken for damaged | The run stops at the block, as without the flag. 7-Zip gives every file one |
| 7z blocks in Zstandard, Brotli or LZ4 | Never taken for damaged | The run stops at the block, as without the flag, for the same reason as the ZIP methods above |
| tar | Accepted, never acts | A tar has no checksums for file data, so damage in it is not detected, with or without the flag: the file is extracted as stored. A damaged header or a tar cut short is refused when it is opened |
| `.tar.gz`, `.tar.bz2`, `.tar.xz`, `.tar.zst` | Refused | The stream is checked whole before anything is extracted, so damage stops the run with the archive untouched. What follows damage in one stream cannot be decoded, and its entries cannot even be listed |
| RAR 5 and RAR 4, not solid, single files and volume sets | Supported, each file on its own | UnRAR decodes and checks each file itself. Only its error for damaged data (`ERAR_BAD_DATA`) while decoding the file counts as damage, and only once HatchZip has read every byte of the file's pieces from its volumes itself and parsed the headers UnRAR reads to find the file and its continuations, field for field the same as when the archive was checked: UnRAR reports a read the system failed, and a continuation header it could not find or that now says something else, with the same code, so a volume that is gone, shorter, fails a read or no longer holds those headers stops the run as before, as does any other error. A file any of whose headers records no CRC-32 (a RAR 5 file with a BLAKE2 hash, `rar -htb`, or none) is never taken for damaged, and neither is a file that UnRAR ends shorter than its recorded size without an error: UnRAR checks no checksum it does not have. Saved: the bytes UnRAR handed out before it reported the damage. It checks a file's checksum once the file is decoded, so a file that only fails its checksum is saved whole, with some bytes wrong. Every other file is extracted whole, and every volume is freed and removed as usual, also those of a damaged file that spans several |
| RAR 5 with encrypted files (`rar -p`, `rar -hp`) | Supported, as above | RAR 5 keeps a check value for the password with each encrypted file, which UnRAR compares before it decodes the file, so data that fails with a proven password is damage. A wrong password is refused as before, with nothing changed. An archive with an encrypted file that has no check value is refused |
| RAR 4 with encrypted files | Refused | RAR 4 records no check value for the password, so in an encrypted file a wrong password fails exactly as damage does |
| Solid RAR | Refused | Each file is decoded together with the files before it, so there is no file after a damaged one to go on to. A solid RAR is extracted only with `--keep-archive` in any case |
| Any other archive with encrypted entries | Refused | A wrong password fails an entry's checksum exactly as damage does. ZIP proves the password on one entry and 7z on one block, so another entry under another password would be taken for damaged |
| Any archive, while existing files are replaced (`--replace`, `--skip-existing`, `--keep-both`) | Refused: the flags cannot be combined, and an extraction that already replaces files does not take it | A replaced file is deleted when the run completes, and a damaged entry would leave nothing whole in its place |

Out of scope for every format, and refused as without the flag: damage to the index (a ZIP central directory, a 7z header), to a ZIP local header, to a tar or RAR header, and a missing volume of a split set. A fresh archive with any of these is refused when it is opened, before anything is touched, so other programs can still try it. A ZIP whose index is missing or damaged can be read without it with `--salvage` (see [Salvage](#salvage)). A volume that goes missing while a run is under way, and a read the system fails, stop the run as a failed read, with nothing taken for damaged.

Only what a decoder reports for data it cannot decode counts as damage. A decoder that could not get memory does not: LZMA and LZMA2 grow their dictionary while decoding and say so as an error of its own, and the bzip2 decoder answers a failed allocation as if its input had ended, so a bzip2 block that ends early is not taken for damaged.

An entry is given up on only after its unit failed twice at the same entry, in the same way, at the same byte. On a local drive the second decoding reads the archive from the disk, past the operating system's cache, so a misread the cache kept is not read again. On a network share or a FUSE or overlay file system it cannot, and an entry whose second decoding read any bytes through the cache is not given up on: the run stops with nothing cut. It does not show where wrong bytes that repeat come from: a drive that returns the same wrong bytes every time fails twice the same way.

The 7z rows were checked against 7-Zip 26.05 on archives it wrote (`crates/core/src/archive/fixtures/7z/solid-lzma2.7z` and `solid-copy.7z`, damaged at the offsets their README lists): for a file failing its CRC-32 in the middle of an LZMA2 block, in the middle of a stored block and in the last file of one, `7zz x` and HatchZip both give every other file whole and that file with its one wrong byte. For a block whose decoder fails in the fourth file of six, both give the three files before it whole and nothing of the two after it; of the fourth, 14,000 bytes long, `7zz x` writes the 7,768 bytes before the damage and HatchZip saves 7,168. For a decoder failure in the last file, 8,000 bytes long, `7zz x` writes 4,056 bytes and HatchZip saves 3,072.

## Salvage

`extract --salvage` (`crates/core/src/salvage.rs`) reads a ZIP without its central directory, for a file cut short (a partial download) or with a damaged index. It never truncates or writes the archive: it opens it read only, so it always keeps it, and is not an in-place extraction.

The scan starts at the first local header (offset 0, or the first plausible one behind a self-extractor's program or a split marker) and follows the headers in file order until it meets a central directory or end record, or the file ends.

| Entry | What salvage does |
|---|---|
| Stored or deflated, sizes in the local header | Decoded within those sizes, CRC-32 and both sizes checked. A deflate stream that ends before its compressed size is damage |
| Sizes in a data descriptor (flag bit 3) | Deflate: decoded to the end of its stream, then the descriptor there (with or without its signature, 32-bit or ZIP64 sizes) must hold the same CRC-32 and sizes. Stored: the end is the first descriptor signature whose CRC-32 and sizes match the bytes before it; when only the sizes of one match, the entry is damaged and the scan goes on after it |
| ZIP64 local header | Sizes from the ZIP64 extra field, uncompressed first |
| Encrypted (ZipCrypto or AES) | Skipped and listed; no password is asked |
| Another method (bzip2, zstd, LZMA, Deflate64, PPMd and so on) | Skipped and listed; the scan goes on after its compressed size, or by signature when the size is unknown |
| A name outside the output folder, one the system cannot create, a path through a link, or a path already taken | Skipped and listed; nothing in the output folder is replaced |
| A regular file already at the path with the entry's size and CRC-32 | Counted as already there, as a second salvage into the same folder finds its own files; not written again and not listed |
| A `<name>.hatchzip-part` at the path, left by a salvage that was stopped (salvage has no Ctrl+C handler) | Skipped and listed with the part file's path, to delete before running again; never removed by salvage |
| Damaged data | Listed. The next header is after the entry's known end, or found by searching for the next plausible local header signature (a known method, a version up to 6.3, a name) |
| Bytes that are not a header | Listed as damaged bytes, up to the next plausible header |
| The file ends inside an entry | Listed, and the scan ends |

Names are decoded as UTF-8 when flag bit 11 says so, from Info-ZIP's Unicode path field when its CRC-32 matches the stored name, and as code page 437 otherwise. The modification time comes from the extended timestamp field, or the DOS time read in the local zone. Permissions and symbolic links are recorded only in the central directory. When the scan reaches it, the records that are there whole (all of them, or those before a cut inside it) are read after the last entry, and each applies to the salvaged file with the same name, CRC-32 and size: a Unix or macOS mode gives a file its permission bits, and an entry recorded as a symbolic link is made as one in place of the file holding its target, under the checks extraction makes (no empty target, no NUL byte, no target longer than the system allows), or else listed as not salvaged with the reason and its file removed. Making links rather than listing them keeps a salvaged app or source tree whole, and the link is made only after every file is written, as extraction makes links, so no later entry is written through it. Without the index, or for an entry its records do not cover, a file gets default permissions and a link comes out as a file holding its target.

A searched-for header can be a false one inside an entry's data. It is checked like any other, so it is listed as damaged or cut and never written unless its data and CRC-32 check out. A split set is read whole, as extraction joins it: given `.zip.001` or `.z01`, salvage reads every volume that follows it in order, so entries in later volumes and ones that cross into the next volume are salvaged too. A native split ZIP whose `.zip`, which holds the index, is missing is read as far as its `.zNN` parts go.

`crates/cli/tests/salvage.rs` cuts archives inside a header, inside stored and deflated data, at an entry's end, right after the last entry, inside the central directory and inside the end record; cuts streamed archives (every entry with a data descriptor, a stored entry whose data holds a false descriptor signature, ZIP64 entries) inside each entry's data and descriptor; damages one entry's data, and one header's signature, in the middle with and without the index; and checks names with `../`, an AES entry, an output file that is already there (with other bytes, and as an earlier salvage left it), a part file left behind, links and modes from a whole and a cut index (`ditto`-style Unix ZIPs), a `.zip.001` set and a native split ZIP read through every volume (the latter also without its `.zip`), and that the archive's bytes are unchanged after every run.

## 7z solid blocks

A solid block is freed once all of it is extracted, unless it is LZMA2 alone, holds 512 MiB of output or more and has restart points: then, when it does not fit whole, it is extracted front to back and its bytes are freed behind the last restart point a crash could resume from ([How it works](how-it-works.md#7z-solid-blocks)). Below is how the restart points are found, which `hatchzip check` also reports.

An LZMA2 stream is a list of chunks and a zero byte. Each chunk's header gives its packed and unpacked length, and its control byte says what the chunk resets:

| Control byte | Chunk | Resets |
|---|---|---|
| `0x00` | End of the stream | |
| `0x01` | Uncompressed | Dictionary |
| `0x02` | Uncompressed | Nothing |
| `0x80` to `0x9F` | LZMA | Nothing |
| `0xA0` to `0xBF` | LZMA | State |
| `0xC0` to `0xDF` | LZMA | State and properties |
| `0xE0` to `0xFF` | LZMA | State, properties and dictionary |

A chunk that resets the dictionary borrows nothing from the output before it, so a fresh decoder started there needs no saved state. Those chunks are the restart points. `crates/core/src/archive/lzma2.rs` follows the chunk headers of a block, decoding nothing, and returns them. A stream is accepted only if a decoder could accept it: it begins with a dictionary reset, every reset is followed by new properties before LZMA data, every chunk lies inside the block's packed bytes, the end marker is the block's last byte, and the chunks add up to exactly the output the header declares. The bytes are untrusted, so sizes are added with checks, and the walk stops after 4,194,304 chunk headers per archive or 1,048,576 restart points per block and reports the block as not mapped.

The headers lie a chunk apart, and a chunk is 64 KiB of packed data at most, so reaching them all costs about as much as reading the block, however it is read. The walk reads the block once from its start, in order, 256 KiB at a time, and picks the headers out of what it read. Seeking to each header and reading only that was measured to be about 10 times slower on a block that is not in the page cache ([the figures](#what-the-search-costs)). The caller can end the walk before any read; the walk then returns the restart points of the part it covered, marked as a part.

`check` reports this for every 7z block of 512 MiB of output or more, the size from which a single file is streamed: one note in its text, and a `solid_blocks` list in `--json` with the number of restart points and the most output between two of them. `extract` follows the chunk headers of such a block in full, with no time limit, only when it may stream it: when it frees the archive's space on the output's disk, extracts every entry and the filesystem can punch. `check --keep-archive` never searches, in text or in JSON, where `solid_blocks` is then `null`: a kept archive is never released, so restart points have no bearing on it.

`check` gives the search one second per archive, shared by the archive's large blocks. The limit is on time because what a block costs depends on the disk and the cache more than on the archive: in the runs below the same pass took 10 times as long per GiB from a disk image with an empty cache as from the page cache, on one SSD, and slower disks were not measured. No number of chunks is both worth having on a fast disk and safe on a slow one. The limit is asked before every read of 256 KiB, so the search overruns it by one read at most. A block the search did not finish is reported as searched in part and never as if it were whole:

- The text says "has at least N restart points: the search stopped at its time limit, X of output into the block", and gives no spacing.
- In JSON, `restart_points_complete` is `false`, `restart_points` counts the part that was searched, `searched_uncompressed_size_bytes` says how much output that part holds, and `max_restart_spacing_bytes` is `null`, since the widest gap may lie in the part that was not searched.
- When the part searched holds no restart point, the reason is `time_limit`, not `no_dictionary_resets`.

In its text `check` prints the plan before the search starts and the note follows at most a second later, so the search has no progress line of its own. `check --json` writes nothing but its one document, which the search delays by at most a second per archive.

Only a block that is LZMA2 and nothing else is searched. For the others the report says why not:

| Block | Reported as |
|---|---|
| LZMA2 with no dictionary reset after its start | `no_dictionary_resets`: zero restart points |
| LZMA, the method before LZMA2, which has no chunks | `lzma` |
| A filter (BCJ, ARM64, Delta) in front of LZMA2 | `filter`: the chunk headers are there, but a restart also needs the filter's state, which is not worked out |
| BCJ2, which reads four packed streams at once | `bcj2` |
| Encrypted | `encrypted` |
| PPMd, Bzip2, Deflate and any other method | `other_method` |
| Data that does not read as the LZMA2 stream the archive's header describes: a chunk header that no decoder accepts, chunks that do not add up to the declared sizes, or a dictionary size the format does not define. Whether the data or the header is at fault is not known | `invalid_chunks` |
| More chunks or points than the limits above | `too_many_chunks` |
| The archive could not be read where the block lies | `read_error` |
| The search stopped at its time limit before it found a restart point | `time_limit`: zero restart points so far, with `restart_points_complete` `false` |

Whether a block has restart points depends on how it was written. Measured with 7-Zip 26.05 on an Apple M6 with 12 threads (macOS 27.0, APFS):

| Command | Block | Restart points |
|---|---|---|
| `7zz a -mf=off` (level 5, 32 MiB dictionary, all 12 threads) on 771.5 MB in 208 entries | One LZMA2 block, 146.1 MB packed | 5, 128 MiB of output apart |
| The same with `-mmt=2` | One LZMA2 block, 145.4 MB packed | None |
| `-mx=1 -mmt=4` (256 KiB dictionary) on 2.2 MB | One LZMA2 block | 2, 1 MiB of output apart |
| `-m0=lzma2:d=64k:c=128k -mmt=4` on 540 KB | One LZMA2 block | 4, 128 KiB of output apart |
| `-m0=lzma2:d=64k -mmt=1` on 450 KB | One LZMA2 block | None |

The last three rows are fixtures in `crates/core/src/archive/fixtures/7z`, which also holds one small archive each for LZMA, PPMd, a filter in front of LZMA2, BCJ2 and an encrypted block. The tests decode each LZMA2 fixture the ordinary way, with every file's CRC-32 checked, then again from every restart point with a fresh `Lzma2Reader` that is given only the bytes from that point on, and compare the two. They also cut a stream at every byte and damage it at random, and check that the walk answers without a panic, and they end the walk after every possible number of reads and check that what comes back is the beginning of the whole map and says it is a part. The `sevenz` fuzz target runs the walk on blocks of any size.

### What the search costs

Measured on the same machine (Mac18,1, 32 GiB of memory, internal SSD) with two archives of data that does not compress, which gives the most chunks per byte: `head -c N /dev/urandom | 7zz a -sidata.bin -mx=1 -mf=off`. 7-Zip stored the data in chunks of 47.7 KB on average, with a dictionary reset every 1 MiB of output.

| Archive | Where | Chunks | Restart points |
|---|---|---|---|
| A, 1 GiB | The internal SSD (APFS) | 22,528 | 1,023 |
| B, 5 GiB | A sparse APFS disk image, stored on the same SSD | 112,640 | 5,119 |

The whole block, read both ways by a test program that does the walker's reads and nothing else:

| Archive | Page cache | A seek and a 4 KiB read per chunk | One pass in 256 KiB reads |
|---|---|---|---|
| A | Holds the archive | 22,529 reads, 92.3 MB: 0.02 s | 4,097 reads, 1.07 GB: 0.04 s |
| A | Emptied of it | 1.61 s to 1.76 s (3 runs) | 0.16 s (2 runs) |
| B | Holds the archive | 112,641 reads, 461.4 MB: 0.10 s to 0.13 s (3 runs) | 20,482 reads, 5.37 GB: 0.18 s (2 runs) |
| B | Emptied of it | 21.0 s and 21.3 s | 1.76 s and 1.79 s |

With the cache emptied, a pass in 1 MiB reads took as long as one in 256 KiB reads (0.16 s on A, 1.75 s on B), and one in 4 MiB reads took longer (0.24 s on A).

`hatchzip check --json`, the whole command, release builds with the search written both ways:

| Archive | Page cache | A seek and a read per chunk, no time limit | One pass, one second (what `check` does) |
|---|---|---|---|
| A | Holds the archive | not measured | 0.04 s, complete (3 runs) |
| A | Emptied of it | 1.64 s, complete | 0.17 s, complete (3 runs) |
| B | Holds the archive | 0.16 s to 0.18 s, complete (3 runs) | 0.19 s to 0.22 s in 8 runs and 0.62 s in one, all complete |
| B | Emptied of it | 13.4 s and 16.0 s, complete | 1.02 s (3 runs), stopped at the limit: 2,822 to 2,908 restart points in 2.96 GB to 3.05 GB of the 5.37 GB of output |

The cache was emptied without root. For B the disk image was detached and attached again before each run. For A the archive was mapped and `msync(MS_INVALIDATE)` called on the mapping. Before each run `mincore` reported none of the archive's pages in memory (0 of 65,541 and 0 of 327,701 pages of 16 KiB). The image file had none of its own pages in memory either, each of the three times that was checked. `purge` needs root and was not used.

Not measured: a hard disk, a USB drive, a network share, or any disk other than this SSD. There a pass takes as long as reading the block from that disk does, and the search covers less of the block before its limit. A single read that stalls is not interrupted: the limit is asked between reads. Also not measured: Linux and Windows, other 7-Zip versions and thread counts, and other programs that write 7z.

## Standard input

`extract -` (`crates/core/src/stream.rs`) reads a tar from a pipe, front to back, with the decoders' own streaming readers (flate2's `MultiGzDecoder`, bzip2's `MultiBzDecoder`, lzma-rust2's `XzReader`, zstd's `Decoder`), never the resumable ones in-place extraction uses. The first six bytes choose the decoder; PK, 7z and RAR signatures are refused before the output folder is created, since a ZIP and a 7z keep their index at the end. Nothing is truncated or journaled.

Entry names and kinds go through the same `tar::describe` as every tar, and the same name checks as an extraction: names that leave the folder, names the system can't create, paths through a link and HatchZip's own writing suffixes are refused. Each entry is also checked against every path the stream had before it, as `check_layout` checks a whole archive: a path that appears twice, a path under a file or link entry (a link is only made after the last entry, so a file under it would put a folder in its place), and names that differ only in case where the output folder is not known to keep them apart are refused before anything of the entry is written. On Linux, where the output's file system takes `O_TMPFILE`, each file is created with no name, flushed, and linked into its folder with `linkat`, which never replaces a name; folders are reached from the output one component at a time without following a link, and the run never removes anything (`docs/design/stream-batch-flush.md`). Hard links there go only to files the run wrote, and are copied, with the copy checked against the bytes written, where the volume can't link; folder modes and times are set only on folders the run created under a folder nobody else can rename entries in. Elsewhere each file goes to `NAME.hatchzip-pipe`, is flushed, and is renamed without replacing anything. Long-name, long-link and pax records in front of an entry are held in memory, so together they are limited to 1 MiB, as for a tar file, and a stream with more is refused before their data is read. A record with no entry after it is damage (status 4); input whose first header has no valid checksum is refused as not a tar. Anything already at an entry's path is read past and kept, so a rerun of a stream that stopped adds only what is missing. On that path a leftover `.hatchzip-pipe` is removed, which is safe because the stream can always give its bytes again; on Linux's unnamed-file path it is left alone. In-place extraction's `.hatchzip-part` is never removed, since it can hold bytes already cut from an archive. Links are made, and folder modes and times set, after the last entry, as in-place extraction does.

A download cut between two entries reads like a tar that ends, so the run requires the end marker (a zero block) before end of input, and then drains the decoder so its checksum (gzip CRC-32, xz check, zstd checksum) is verified. Either failure exits with status 4, keeping the files written. The free space is checked before each file against its header size plus `--keep-free`, and `ENOSPC` during a write is reported the same way: status 3, and the part file removed.

`crates/cli/tests/stdin.rs` covers every format, a cut-off stream, a rerun over a finished and a partial output, leftover part files, ZIP and 7z refusal, and the space stop. `.claude/skills/verify/features/tar-stdin.md` kills a real run mid-file and checks the rerun.

## `.tar.bz2`

The scan finds bzip2 block and end signatures at every bit offset. A candidate is accepted only when the preceding block decodes with its stored CRC in a synthetic one-block stream. False signatures inside compressed data are ignored. Every stream's combined CRC is checked, including concatenated streams. Restarting a block needs its bit offset, level and running combined CRC, with no window; the tar state and crash protocol are shared with gzip and xz through `targz::Feed` and `TarStream`. Real GNU tar 1.35 and bzip2 1.0.8 fixtures cover levels 1 and 9, multiple blocks, concatenated streams, split sets, damage and signatures inside a Huffman table and the second block's bitmap.

## `.tar.zst` and `.tar.xz`

Both are implemented (`tarxz.rs` with the container in `xz.rs`, and `tarzst.rs`). Both fit the engine `.tar.gz` uses: one solid unit, extracted front to back by the shared tar parser, which already keeps the tar parser state separate from the decoder. Where the format has independent pieces, the point is just an offset.

Measured on a 503,070,720-byte tar (the dataset from [How it works](how-it-works.md#compressed-tar): seven 50 MB random files, six 25 MB text files, 2,000 small JSON files):

| Command | Independent pieces | Window a mid-piece restart needs |
|---|---|---|
| `zstd -3` (the default level), `zstd -3 -T0`, `zstd -19 -T0`, `zstd --long=27 -T0` (zstd 1.5.7) | 1 frame each | 2 MiB at `-3`, 8 MiB at `-19`, 128 MiB with `--long=27` |
| `pzstd -p 4` | 60 frames (plus 60 skippable frames) | none at frame starts |
| `xz -6` (xz 5.8.2, multithreaded by default) | 20 blocks of 24 MiB (3 times the 8 MiB dictionary) | none at block starts |
| `xz -6 -T1` | 1 block | 8 MiB dictionary plus the LZMA state |

**`.tar.xz`: implemented** (`tarxz.rs`, container in `xz.rs`). An xz block decodes on its own: it starts with a fresh LZMA2 state and dictionary, and the index at the end of the stream lists every block's compressed and uncompressed size. So the format works as planned:

1. Before anything is touched, the stream footer and the index are read from the end, so the block extents cost no decoding, and each block header the walk reaches is validated against the index.
2. A resume point is the start of a block: its compressed offset, its offset in the tar, and the tar parser state, exactly as for gzip member starts. No window is stored.
3. Each block is decoded with a fresh `Lzma2Reader` (and the BCJ or delta filters its header lists), and its CRC-32 or CRC-64 is checked before the next block starts. SHA-256 and unknown checks or filters are refused on opening.

A resumed run parses the container again from its end. Blocks an earlier run punched away have no headers left, so their extents come from the index alone and they are marked unvalidated; only the blocks from the resume point on are read whole. The walk refuses a journal whose point is not exactly such a block header.

The default 24 MiB blocks give a candidate point every 24 MiB of output, far more often than the 256 MiB step needs. Since blocks are independent, the next few could also be decoded on other cores while one is written, as `lzma-rust2`'s own `XzReaderMt` does; the extraction decodes one block at a time today.

A single-block file (`xz -T1`) has no restart point except its start, and nothing can be freed while its block decodes, so it is refused for in-place extraction with a message naming `--keep-archive`, which extracts it and keeps the archive. Restarting inside a block would mean saving the LZMA2 decoder at a chunk boundary: the dictionary (8 MiB at `-6`, 64 MiB at `-9`), the probability tables, the range coder and the state machine. The dictionary would go to a side file written before each journal update, 8 or 64 MiB per 256 MiB step. `lzma-rust2` keeps that state private, so this needs a fork.

**`.tar.zst`: implemented** (`tarzst.rs`). A zstd frame decodes only from its start, and the CLI writes one frame however many threads it uses, so the format works at frame boundaries and nowhere else. The container is walked before anything is decoded: frame magic, the header (window, content size, dictionary), every block header, and the optional XXH64. Skippable frames are skipped, including the one `pzstd` writes before every frame and the seekable format's table at the end. A resume point is a frame start, with no window and no decoder state. Each frame is decoded by the `zstd` crate through a reader bounded to that frame's bytes, so a decoder cannot read into the next frame, and its checksum is verified before the next frame starts, which is before the bytes behind it can be punched. Refused before anything is touched: a frame that names a dictionary, and a window over 1 GiB (`--long=31`). A single-frame file, which is what the CLI writes even with `-T0`, has no restart point but its start, so it is refused for in-place extraction with a message naming `--keep-archive`, which extracts it and keeps the archive. A stream whose frames carry no checksum is refused in place for the same reason as xz's `--check=none`, and extracts with `--keep-archive`. Restarting inside a frame would need the state libzstd keeps private:

- the window: the last 2 MiB to 128 MiB of output, depending on the frame header, which is far too large for the journal and spans tar headers and several files, so it would go to a side file at each point;
- the entropy state carried between blocks: the previous Huffman table for treeless literals, the three FSE tables for repeat mode, and the three repeat offsets, a few KiB;
- the XXH64 state of the frame checksum, under 100 bytes.

libzstd keeps all of this in an opaque `ZSTD_DCtx` with no way to save or restore it. `ruzstd` holds exactly these pieces in `DecoderScratch`, but it is crate-private, so going inside a frame needs a ruzstd fork with save and load; its decoding speed against libzstd is not measured. The `Walker`'s tar half is the shared one; the decoder half is the `ZstdFeed` in `tarzst.rs`, and the journal's `StreamPoint` carries the `zstd` codec tag.

## Single compressed files

A `.xz` or `.zst` that does not hold a tar (a disk image such as a Raspberry Pi `.img.xz`, an `.iso.zst`, a `.sql.xz` dump) is extracted as one file (`archive/raw.rs`). The container, the decoder, the resume points and the punching are the ones `.tar.xz` and `.tar.zst` use: the walkers in `tarxz.rs` and `tarzst.rs` feed either the shared tar parser or a one-file parser, which hands the whole decoded stream out as the data of one entry. Nothing in the engine or the journal knows the difference: a point is journaled as a `TarAt::File` at data offset 0, with the decoded offset as both its tar position and the bytes written. The journal's `format` is `xz` or `zst`, which builds before this one refuse as unknown.

- **Which files.** A stream named `.tar.xz`, `.txz`, `.tar.zst` or `.tzst` is a tar as before. Under any other name the first 512 bytes it decodes to decide (`compressed_tar` in `archive/mod.rs`): a first block with the `ustar` mark or a header checksum that adds up (an old tar) is a tar; anything else is one file. What a header looks like decides, not whether the tar parser takes it, so a tar whose first entry is refused (a sparse file, an oversized header) is still refused as a tar and never extracted as one file. Zeros are one file under a bare name, even a stream as short as an empty tar: taken as a tar it would extract nothing and remove the compressed file, losing the file and its length, while extracted as a file it loses nothing. An empty tar under a tar name is still a tar. `--nested` and the app's nested offers take only names that say archive, so a bare `.xz`, `.zst`, `.gz` or `.bz2` inside an archive is never extracted: those are mostly logs, man pages and web assets, and gzip may not write one again byte for byte once an in-place run removed it. A stream that can't be read that far is opened as a tar, as every xz and zstd stream was before, and that open reports the damage or the read error before anything is touched.
- **The name.** The archive's name without a split set's number and without `.xz`, or `.zst` or `.zstd`, as `xz -d` and `zstd -d` name it: `game.img.xz` gives `game.img`. A name without that suffix gets `.out` added, so the output never takes the archive's own name. Without `-o`, the output folder is the archive's own (`session::default_output_for`), so `extract game.img.xz` writes `game.img` next to it, as `xz -d` does: a folder that holds one file named almost like the folder adds only a step. The file's name is checked like any entry's, so one already there is refused before anything is touched unless `--replace`, `--skip-existing` or `--keep-both` is given. A `.xz` that holds a tar still gets a folder of its own (`backup.xz-extracted`). The desktop app's "Extract to a folder" and its "Always in a folder" setting put the file straight into the chosen folder. The link check made on a default folder named after the archive is not made on the archive's own folder, which whoever supplied the archive does not choose. Android extracts into the folder the person picks, as before.
- **The size.** It has to be known before the first byte is handed out: the space check, the part file and every resume point carry it. For xz it is exact from the index, which lists every block's uncompressed size, the freed ones' too, so a resumed run's journal is checked against it, and the bytes written at the point against the blocks before it. For zstd it is the sum of the frames' content sizes when every frame header gives one. `pzstd` (1.6.0) leaves it out of every frame, and so does `zstd` reading a pipe; then the frames are decoded once only to count, every checksum verified, before the scan decodes them again, so such a file is decoded three times in all. Refusing such files in place would have refused every `pzstd` file, the common way to get several frames. A resumed run takes the size from its journal, and checks it against the frames left when they all give their sizes. Either way the walk stops as damage when the stream decodes to more or fewer bytes than the size.
- **In place.** The rules are `.tar.xz`'s and `.tar.zst`'s: one block or frame, or no checks, extracts only with `--keep-archive`, and an empty file extracts in place.

Measured on an Apple M6 (macOS 27.0) with a 301,052,632-byte file (120 MB random, 100 MB zeros, 81 MB base64 text), from the release build: `xz -T0 -6` (xz 5.8.4) wrote 12 blocks with CRC-64, 182,317,956 bytes, and `pzstd -p 4` (1.6.0) wrote 36 frames with XXH64 and no content sizes, 181,095,018 bytes. Both extracted in place and the output's SHA-256 matched the source. The archive's allocated size, sampled every 10 ms, went from 173.9 MiB to 17.8 MiB for xz and from 172.7 MiB to 23.4 MiB for zstd before the archive was removed; at the 256 MiB step a 287 MiB file gets one point, so the peak of archive plus output was 444.9 MiB and 428.7 MiB. With the step set to 32 MiB (`HATCHZIP_STREAM_STEP`, debug build, sampled every 50 ms) the peaks were 325.2 MiB and 305.4 MiB, against 461 MiB for the archive and the output side by side. Killed after the second punch, each resumed from its point and matched. The same file as one block (`xz -T1`) and one frame (`zstd`) was refused in place, unchanged, and extracted with `--keep-archive`. `crates/cli/tests/raw.rs` covers both codecs: several blocks or frames, every crash step at several points, repeated crashes, damage and truncation, one block or frame, no checks, an empty file, `restore`, `list` and `check`, and journals whose point names another file, size or offset.

A `.gz` or `.bz2` that holds no tar (`dump.sql.gz`, `disk.img.bz2`) is one file the same way, through `targz::Walker` and `tarbz2::Walker`: the same deflate block, gzip member, bzip2 block and stream points, the same punching, multi-member gzip and concatenated bzip2 streams included. Neither container says how long the output is. A gzip member's ISIZE is its length modulo 4 GiB, so a 4.4 GB image reads as 105 MB in `gzip -l`, and bzip2 records no length at all. So a fresh run always decodes the stream once to count it, every CRC verified, before the scan decodes it again, three decodes in all; a resumed run takes the size from its journal. There is no one-piece refusal: a gzip member has deflate block boundaries throughout, and bzip2 has a block every 100 to 900 kB. The name drops `.gz` or `.bz2`. A stream named `.tar.gz`, `.tgz`, `.taz`, `.tar.bz2`, `.tbz2` or `.tbz` is a tar as before; under any other name the same header check as for xz and zstd decides, and a head that can't be read stops the run as damage, as it did before.

Measured on the same Apple M6 with the release build, on a 301,052,632-byte file as above: `gzip -6` (one member, 181,790,424 bytes) and `bzip2 -9` (181,998,635 bytes) both extracted in place with the SHA-256 matching; the archive's allocated size went from 173.4 MiB to 23.7 MiB and from 173.6 MiB to 23.2 MiB before it was removed, and the extraction took 0.81 s and 17.25 s. Killed after the second punch with a 32 MiB step (debug build), each resumed and matched. A 4,400,000,000-byte sparse file (1 MB of random data at each end, zeros between) compressed with `gzip -1` to 21,194,815 bytes, which `gzip -l` reports as 105,032,704 bytes, listed as 4,400,000,000 bytes and extracted to a file `cmp` found identical. `crates/cli/tests/raw.rs` runs every test above with multi-member gzip and multi-stream bzip2 as well.

## Formats not supported yet

HatchZip recognises these formats by their signature and refuses them before anything is touched, naming a tool that extracts them. `hatchzip check` and `hatchzip extract` exit with status 1. The signatures it looks for:

| Format | Signature HatchZip looks for | A tool that extracts it |
|---|---|---|
| `.dmg` | A UDIF `koly` block, version 4, in the last 512 bytes | 7-Zip (`7zz x`, checked with 7-Zip 26.05), or `hdiutil attach` on macOS |
| `.cab` | `MSCF` followed by four zero bytes at the start | 7-Zip lists Cab among the formats it reads (`7zz i`); not checked on a sample |
| `.lz4` (a plain file, or `.tar.lz4`) | The LZ4 frame magic `04 22 4D 18` at the start | `lz4 -d`, then HatchZip on the `.tar` if it holds one |
| `.wim` | `MSWIM` and three zero bytes at the start | 7-Zip or wimlib |
| `.xar`, `.pkg` | `xar!` at the start, then version 1 after the header size | `xar -x`, or `pkgutil --expand` on macOS for a `.pkg` |
| `.cpio` | `070701` or `070702` and a header of hex digits, `070707` and a header of octal digits, or the binary magic `0x71C7` in either byte order with a name ending in a zero byte where its size says | `cpio -id`, or `bsdtar -xf` |
| `.Z` | `1F 9D` at the start, then a byte with a code size of 9 to 16 bits and the two reserved bits clear | `uncompress` or `gzip -d`, then HatchZip on the `.tar` if it holds one |
| `.lzh`, `.lha` | `-lh` at byte 2, a method of `0` to `7` or `d`, and `-` at byte 6 | `lha x`, or 7-Zip |
| `.arj` | `60 EA` at the start, then a main header (file type 2) of at most 2600 bytes | 7-Zip, or `arj x` |

Checked with `hatchzip check` built from main on macOS 27.0, on an image made with `hdiutil create -format UDZO` and a file compressed with `lz4` 1.11.1. No sample `.cab` was checked, as no tool that writes one was installed; the tests use a crafted header.

The later signatures were checked the same way on macOS 27.0 with files made by the tools installed there: cpio archives in the `newc`, `odc` and `bin` formats and a `.xar` from `xar -cf`, a `.pkg` from `pkgbuild`, a `.wim` from `7zz a -twim` (7-Zip 26.05) and a `.tar.Z` from `compress`. No `.lzh` or `.arj` sample was checked, as no tool that writes one was installed; the tests use crafted headers. The messages:

```text
error: game.dmg is a disk image (.dmg), which HatchZip doesn't extract yet. 7-Zip can extract it, and on macOS hdiutil attach opens it; see github.com/xevrion/hatchzip/blob/main/docs/formats.md. Nothing was modified
error: notes.lz4 is LZ4-compressed (.lz4), which HatchZip doesn't extract yet. Decompress it with lz4 -d first; if it holds a tar, HatchZip can extract that; see github.com/xevrion/hatchzip/blob/main/docs/formats.md. Nothing was modified
error: t.wim is a Windows image (.wim), which HatchZip doesn't extract yet. 7-Zip or wimlib can extract it; see github.com/xevrion/hatchzip/blob/main/docs/formats.md. Nothing was modified
error: t.pkg is a xar archive (.xar or .pkg), which HatchZip doesn't extract yet. xar -x extracts it, and on macOS pkgutil --expand opens a .pkg; see github.com/xevrion/hatchzip/blob/main/docs/formats.md. Nothing was modified
error: newc.cpio is a cpio archive (.cpio), which HatchZip doesn't extract yet. cpio -id or bsdtar -xf extracts it; see github.com/xevrion/hatchzip/blob/main/docs/formats.md. Nothing was modified
error: t.tar.Z is compress-compressed (.Z), which HatchZip doesn't extract yet. Decompress it with uncompress or gzip -d first; if it holds a tar, HatchZip can extract that; see github.com/xevrion/hatchzip/blob/main/docs/formats.md. Nothing was modified
error: old.lzh is an LHA archive (.lzh or .lha), which HatchZip doesn't extract yet. lha x or 7-Zip can extract it; see github.com/xevrion/hatchzip/blob/main/docs/formats.md. Nothing was modified
error: old.arj is an ARJ archive (.arj), which HatchZip doesn't extract yet. 7-Zip or arj x can extract it; see github.com/xevrion/hatchzip/blob/main/docs/formats.md. Nothing was modified
```

A `.cab` gets the `.dmg` message's form, "is a cabinet file (.cab)", naming 7-Zip. A `1F 9D`, `60 EA` or binary cpio magic without the structure that follows it in the real format gets the ZIP reader's message, not a wrong name. A file that also ends with a ZIP end record whose comment runs to the end of the file, such as an ISO with a ZIP appended, is still read as a ZIP, as before. ar archives, `.deb` and `.rpm` packages and ISO 9660 and UDF images are no longer refused: see [Packages and disc images](#packages-and-disc-images). A file with none of these signatures still gets the ZIP reader's message, `this is not a ZIP archive HatchZip can read`. Research on `.dmg` support is in [Disk images (.dmg)](dmg.md).

## Packages and disc images

An ar archive (`archive/ar.rs`), which a `.deb` is, stores its members one after another with a 60-byte header in front of each and nothing at the end, so it is extracted like a tar: one unit a member, the archive cut behind each. GNU long names (`//` table, `/N`) and BSD names (`#1/N`, the name in front of the data) are read; symbol tables (`/`, `__.SYMDEF`) are skipped. A member cut short is `CutShort`; bytes after the last member that are not a member are refused.

An ISO 9660 image (`archive/iso.rs`) keeps its descriptors, path tables and folders in front and every file's data in extents of its own behind them, normally in the order the writer laid them out. A unit is the data at one place on the disc: files are grouped by where their data starts, and the image is cut behind each group. Names come from Rock Ridge (`NM`, `PX` for modes, `SL` links, `CE` continuations, `CL`/`RE` relocated folders) when the image has it, then Joliet, then the plain names without `;1`. Multi-extent files (the extent flag) are read as one file. An image where data starts before the folders end, or where two files share or interleave their extents, is refused in place and extracts with `--keep-archive`. `restore` rewrites the folder sectors without the records of files already out and patches the volume size in every descriptor.

A UDF image (`archive/udf.rs`) is found by its `NSR02` or `NSR03` descriptor, and its tree is read in place of the ISO 9660 one when both are there, since UDF names carry full Unicode. The anchor at sector 256, the volume descriptors, the partition and its maps (physical, sparable through the physical blocks, and metadata, through the metadata file's own extents) give where the file set descriptor and the file entries are. File entries and extended file entries are read with short, long and extended allocation descriptors, continuations (`AED`), data embedded in the entry and unrecorded extents, which come out as zeros. Virtual partitions, written on CD-R a session at a time, are refused. Units and the in-place check are the ISO 9660 ones. `restore` marks the identifiers of files already out deleted, with their CRC and tag checksum corrected.

An RPM (`archive/rpm.rs`) is a 96-byte lead, a signature header padded to 8 bytes, the main header and then a cpio archive in the `newc` form inside one compressed stream: gzip, bzip2, xz, zstd, the older LZMA, or none. The decoder is picked by the stream's magic, not the header's `PAYLOADCOMPRESSOR`. The listing comes from walking the cpio headers once without keeping the data. Since one stream can't be freed from its end, an RPM extracts only with `--keep-archive`. In `newc` only the last name of a hard-linked file carries the data; the earlier names are made as links once it is out. Devices, pipes and sockets are refused, as is the `07070X` form RPM 4.12 uses for files over 4 GiB.

Tested on Android (aarch64, Termux) with the release build of `hatchzip`: a `.deb` from `dpkg-deb --build` (1.22.6), GNU and BSD ar archives from `bsdtar` 3.8.11, ISO images from `xorriso -as mkisofs` (1.5.8) with Rock Ridge and Joliet, with Joliet only and plain, UDF images written by a script and checked with 7-Zip, and RPMs with gzip, xz, zstd and bzip2 payloads assembled by a script and compared with `bsdtar`. Each `.deb`, ISO and UDF test killed the extraction inside a 300 MB file and resumed, and killed it and ran `restore`, after which the `.deb` matched the original byte for byte, 7-Zip opened the images and the rest extracted. A cut `.deb`, image and RPM each exited 4 with the archive untouched. Not tested on macOS or Windows, and no UDF image from Windows or a Blu-ray authoring tool was checked.

## Dependency licenses

All candidate crates are permissive: zip (MIT), flate2 (MIT or Apache), zlib-rs and libz-rs-sys (Zlib), zstd and zstd-safe (BSD-3), ruzstd (MIT), lzma-rust2 (Apache-2.0), liblzma (MIT or Apache, building only the 0BSD liblzma sources), sevenz-rust2 (Apache-2.0), lz4_flex (MIT), brotli (BSD-3-Clause and MIT), brotli-decompressor (BSD-3-Clause or MIT), zesven (MIT or Apache), tar (MIT or Apache), bzip2 and libbz2-rs-sys (MIT or Apache), encoding_rs ((Apache-2.0 or MIT) and BSD-3-Clause). No GPL-only, LGPL-only or non-commercial terms appear in any dependency tree.

The exception is UnRAR. The `unrar-ng-sys` crate is MIT or Apache, but the bundled C++ code is under the UnRAR freeware license: it may be used to extract RAR archives in any software free of charge, but not to build a RAR-compatible archiver. Distributing it requires the full text of that license, which is in `LICENSE-UNRAR`. This reading is not legal advice.

So UnRAR is optional: the `rar` cargo feature of `hatchzip-core`, `hatchzip` and `hatchzip-gui` compiles it in, and it is off by default. `cargo install hatchzip`, crates.io and distribution builds stay open source throughout, need no C++ compiler, and refuse a RAR archive before touching it, naming the release builds. The release workflow turns the feature on for every target and puts `LICENSE-UNRAR` in every download: the `.tar.gz` and `.zip` archives, the Windows setup, the `.dmg` (inside the app's `Resources`), the `.deb` and `.rpm`, and the AppImage. CI tests both builds.

`xz2` and `liblzma` can't be in the same build, since both declare `links = "lzma"`.

## Hole punching per platform

| System | Call | Notes |
|---|---|---|
| Linux | `fallocate(FALLOC_FL_PUNCH_HOLE \| FALLOC_FL_KEEP_SIZE)` | ext4, XFS, btrfs, tmpfs. Verified on ext4: punching 32 MiB of a 64 MiB file dropped its usage from 65M to 33M; punching an unaligned 4,000,008 bytes of an 8 MiB file through `platform::punch_hole` dropped its allocation from 8,392,704 to 4,399,104 bytes (tmpfs: 8,388,608 to 4,395,008). |
| macOS | `fcntl(F_PUNCHHOLE)` with `fpunchhole_t` | Offset and length must be multiples of the filesystem block size, so HatchZip shrinks the range inwards. Can return ENOSPC on cloned files, which HatchZip treats as unsupported. Verified on APFS: a `.tar.zst` extracted in place on an Apple M4 with every output matched, as measured in [How it works](how-it-works.md#compressed-tar). |
| Windows | `FSCTL_SET_SPARSE`, then `FSCTL_SET_ZERO_DATA` | Without marking the file sparse first, NTFS writes real zeros and allocates the range. HatchZip aligns ranges inwards to 64 KiB and counts 1 MiB per end in the space check. Verified on NTFS: a `.tar.bz2` that Windows `tar -xf` could not fit extracted in place on a 1.66 GB NTFS volume, with every output matched, as measured in [How it works](how-it-works.md#compressed-tar). The probe measures with `GetCompressedFileSizeW`. |
| FAT32, exFAT | None | Only truncation from the end is possible. |
