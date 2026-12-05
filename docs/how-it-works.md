# How it works

This document describes how HatchZip extracts an archive while giving its space back, and why each step happens in the order it does. Read it before changing anything in `engine.rs`, `journal.rs` or `archive/storage.rs` under `crates/core/src`.

## The space problem

A normal extractor reads the archive and writes the output, then the user deletes the archive. At the moment just before that deletion, the disk holds both: the full archive and the full output. For a 180 GB archive that unpacks to 200 GB, that moment needs 380 GB.

HatchZip deletes the archive gradually, in step with writing the output, so the disk never has to hold much more than the output alone.

## Why from the end

Files can be shortened from the end on every operating system and filesystem (`ftruncate`, `SetEndOfFile`). Removing bytes from the start or the middle of a file needs hole punching (`fallocate` on Linux, `FSCTL_SET_ZERO_DATA` on Windows, `F_PUNCHHOLE` on macOS), which FAT32 and exFAT do not support and which behaves differently on each system.

So HatchZip works from the end. Each format describes its archive as a list of **units**: byte ranges that decode on their own, and that can be truncated away once every file in them is safely on disk.

| Format | Unit | Layout |
|---|---|---|
| ZIP | One entry (local header plus data) | Entries in order, then the central directory, the index, at the very end. A self-extracting stub may come first. |
| 7z | One solid block, or one file in a non-solid archive | A 32-byte signature header, the packed blocks in order, then the header (the index) at the end. |
| tar | One entry, including any long-name or pax records before it | Header and data records in order, then zero blocks. There is no index. |
| `.tar.gz`, `.tar.bz2`, `.tar.xz`, `.tar.zst` | The whole archive, extracted from the front instead; see [Compressed tar](#compressed-tar) | One compressed stream holding a tar |
| RAR | One file, from its first header; a solid archive is one unit, extracted only while it is kept; see [RAR](#rar) | Headers and data in order, in one file or over volumes that are complete RAR files, a file split over several of them. There is no index. |

Units are extracted in reverse order of their position in the file. After each batch the archive is truncated to where the lowest unit of the batch begins.

A solid 7z block can only be decoded from its beginning, so it is freed only once all of it is extracted. That makes the largest unit the main cost of in-place extraction: the run needs free space for the output plus roughly the largest unit. 7-Zip's default settings can put a whole archive into one block, which leaves nothing to gain; the space check reports this before anything is touched. For a block of 512 MiB of output or more, `hatchzip check` also says whether its LZMA2 data holds restart points, places where decoding could begin with nothing saved ([format notes](formats.md#7z-solid-blocks)). That is a report only: the block is still freed whole.

For one large file the same cost is avoided where the filesystem can punch holes: see [Freeing space inside a large file](#freeing-space-inside-a-large-file).

Directories and empty files in 7z have no data at all, only header entries. They form one extra unit that starts where the header does, so it is done first and truncating it frees only the header, which is already saved.

## Split archives

A split archive (`game.7z.001`, `game.7z.002`, ...) as 7-Zip writes it is one archive cut into byte ranges. `Storage` (`crates/core/src/archive/storage.rs`) joins the volumes into one logical file. Truncating it to a length deletes every volume that lies wholly past that length and shortens the one it falls in. Volume boundaries need no special handling: a unit may span two volumes, and the volume past it is deleted once the unit is committed.

Any volume's name finds the whole set, and the journal records every volume with its original length so a resume can check that what is left is an untouched prefix.

A first volume that goes missing while later ones that hold entries still to extract are there was moved, not deleted: the first volume is only ever shortened, and deleted with the rest once everything is out. Such a run stops with its journal and saved tail kept, and asks for the volume back, rather than finishing as a run whose archive is gone and deleting the only index of what is left.

### Native split ZIP

A split ZIP as Info-ZIP `zip -s`, WinZip and WinRAR write it (`game.z01`, `game.z02`, ..., `game.z99`, `game.z100`, ..., then `game.zip`) is not a byte split. Every offset in its index is a pair, a part number (a "disk") and an offset from the start of that part's file, the 4-byte split marker `PK\x07\x08` at the start of `.z01` included, and the last part, the `.zip`, holds the central directory. Entries, local headers and the central directory itself can run across part boundaries.

`Storage` joins the parts in disk order like any set, so `.z01` is the first part, locked for the run and deleted last, and the `.zip` is the last, the first to go. Any part's name finds the set: a `.zNN` always, a `.zip` when `.z01` or its journal is next to it. A `.zNN` is a RAR volume instead only next to its `.rar` and `.y99`: RAR names reach `.z00` only after `.y99`, and a RAR set is deleted from its last volume, so `.y99` is there for as long as a `.z` volume is.

The zip crate can't read such a set: it refuses an end record whose disk differs from the central directory's, and otherwise takes the offsets for offsets in one file. So `zip::open_split` reads the index itself, from the end of the joined parts:

1. The end of central directory record, and the ZIP64 end record its locator points at, with each saturated field taken from the ZIP64 record and every other one required to agree with it.
2. The part count. The end record is authoritative: the set must have exactly as many parts as it names, so a missing part (named), a stray one after the last, and a `.z01` next to a `.zip` that is one whole ZIP are refused.
3. Every record's local header offset and disk, from its ZIP64 field when the fixed ones are saturated, mapped to an offset in the joined parts. Each must lie inside its part, the central directory must end exactly where the end records begin, and every record's count must match.
4. On a fresh open, every local header must be where its record says, with the same name, method and encryption flag, and the same CRC-32, read from the data descriptor after the data when the header doesn't hold it. That descriptor is often in a later part, so a part from another copy of the archive, or one in the wrong place, fails here, before anything is touched, rather than as a CRC error after the parts before it were freed.

The crate is then given the same index rewritten for the joined parts: every record with disk 0 and its offset in the joined parts, the fixed fields followed by a ZIP64 field holding exactly the values that need it and every other extra field as stored, and end records for a ZIP that is one file, without the archive comment, which could otherwise hold something the crate takes for another end record. The rewritten index is served by the reader's tail at the central directory's offset, and the reader then ends where it does, since it can be shorter or longer than the stored one. After opening, the crate's entry count, central directory offset and every local header offset must equal what HatchZip checked. Decoding, CRC checks, passwords, the overlap and duplicate name checks and streaming are the crate's and the engine's, exactly as for a ZIP.

The saved tail is the stored index, as for any ZIP, so `restore` copies the original records. A resume rewrites it from the saved tail the same way, with the same result byte for byte, since the rewrite depends only on the stored index and the parts' lengths. Units are entries at their offsets in the joined parts, so a part is deleted once every entry reaching into it is committed, and a stored or deflated entry larger than a step is streamed across part boundaries as in a `.zip.001` set.

A ZIP that is one file must say so: an end record that names another disk, a ZIP64 locator that counts several, or a record on another disk is refused. A disk field saturated to 0xFFFF is read from the ZIP64 end record or the record's ZIP64 field, as APPNOTE allows, so a one-file ZIP64 archive written that way still extracts. That is what a last part on its own looks like, and its entries would even read, but the rest of its index points into the other parts. HatchZip before split ZIP support took a `game.zip` for a whole ZIP and looked for its journal at `game.zip.hatchzip`. So while a split ZIP is extracted, a stub journal at that name says it was written by a newer version; those builds refuse it there instead of extracting the last part on its own. It goes with the journal. The stub is written only where nothing is at that name or an earlier stub is: if a journal of the `.zip` extracted on its own is there, the split ZIP is refused before anything is touched, since a stub over it would lose the only record of that run.

`crates/cli/tests/formats.rs` extracts sets the test writes from a ZIP made by the zip crate, laid out as `zip -s` does: with the split marker, `PK00` or none, upper case names, ZIP64 fields holding every offset and disk with saturated ZIP64 end records, one entry per part, and a boundary inside the central directory, inside a local header and right at one. It kills runs at both commit points after several numbers of commits and checks that what is left is an untouched prefix with every part past `committed_len` gone; kills a streamed entry that spans parts at each step of a resume point; opens the set from every part's name; refuses a missing, stray, empty, lone, linked or foreign part and a wrong index with every part unchanged; and, where Info-ZIP is installed, does the same with sets made by `zip -s 64k`, with `-P` and with `-fz`, one of them past `.z99`. `crates/cli/tests/restore.rs` restores with the cut inside the `.zip`, in the first of many parts (every later part deleted and the index written as a new `.zip`), on a part boundary and with only `.z01` left, with and without ZIP64 fields, kills restore after it wrote the new index, and checks the result by extracting it again and, where installed, with `zip -s 0` and `unzip -t`. `crates/cli/tests/keep.rs` keeps a set byte for byte.

## The saved tail

ZIP and 7z keep their index at the end, which is the first thing truncation removes. Before anything is truncated, HatchZip copies everything after the last unit's data (the "tail") into `<archive>.hatchzip-tail` and records its CRC-32 in the journal. For tar the tail is just the closing zero blocks.

From then on the archive is parsed through `storage::Reader`, which serves the live volumes below the tail offset and the saved tail above it, so the format library sees the archive exactly as it was. Regions already truncated away read as zeros. The zip crate scans backwards over them while looking for its end record, and zeros never match a signature; for tar, the zeros read like the end of the archive, so parsing what is left yields exactly the units still to do.

## The journal

`<archive>.hatchzip` is a small JSON file holding:

| Field | Meaning |
|---|---|
| `format` | `zip`, `split-zip`, `7z`, `tar`, `tar.gz`, `tar.bz2`, `tar.xz`, `tar.zst` or `rar`, so a resume never has to guess from a half-eaten file. A `split-zip` journal must belong to a `.z01` with other parts, and every other one must not |
| `parts` | Every volume with its original length |
| `tail_start`, `tail_crc` | Where the saved tail belongs, and its checksum |
| `output` | The output folder, so a resume can't be pointed elsewhere |
| `total_size` | Total output size, for progress |
| `committed_len` | The archive length after the latest commit. Every unit starting at or past it is done. |
| `links` | Symlinks and hard links to create at the very end |
| `resume` | While a large file is streamed: its unit, how many bytes of it are flushed, the bit of the archive decoding restarts at, and the CRC-32 so far. For a compressed tar, also `stream`, the decoder's and the tar parser's state, tagged `gzip`, `bzip2` or `xz`. See below. |
| `done` | Present and true once the final commit is journaled: every unit is extracted, and only the archive's removal and the links are left. A compressed stream's start may already be punched away by then, so a resume finishes without reading it. |
| `keep` | Present and true when the extraction keeps the archive; see [Keeping the archive](#keeping-the-archive) |
| `case_folders` | Present when entries' names differ only in case: the folders where they meet. The output folder can move to a filesystem that ignores case, and a tar no longer lists the entries it has extracted, so a resume and a restore ask about these again before anything is deleted or written, rather than trusting the answer from the start, and `check` does while there are entries left to plan. `case_beyond_ascii` is set when some of those names go outside ASCII, for a run that goes on where the system normalizes names. A journal with them is at version 7, or 8 with `folders`, which older builds refuse |
| `replace` | Present when the extraction replaces existing files, with `moved` once they are all moved aside; see [Replacing existing files](#replacing-existing-files) |
| `folders` | Present when the archive has folder entries with permissions or a modified time: how many are saved in `<archive>.hatchzip-folders`, and its CRC-32. A resume checks the file before it changes anything. A look at the archive and a restore never read it, and a run with every entry out finishes without it, warning how many folders keep their defaults |
| `folders_left` | Present and true once the links are made and the replaced files settled: a resume only sets the folders and cleans up |
| `only` | Present when only some entries are extracted: the paths chosen and the targets of the hard links among them; see [Extracting some entries](#extracting-some-entries). Always with `keep` |

The journal is at version 3 since `resume` was added. Version 2 journals load as they are; older builds refuse version 3, which matters, because they would delete the half-written file whose archive bytes are already gone. `resume.stream` came later without a new version: `tar.gz`, `tar.bz2` and `tar.xz` journals have it, and builds that don't know those formats refuse the journal before reading it. `split-zip` came the same way: a build that doesn't know it refuses the journal before it reads the archive, though it may first finish a truncation the journal already committed. `done` was added the same way; a build that ignores it truncates and reopens the archive as it always did. The gzip fields are written even at their defaults, because 0.1.8 reads this structure and has no defaults for them; only `kind`, `block`, `level` and `combined_crc` stay out at theirs. A journal with `keep` is version 4, unless a later version takes over: builds from before `keep` refuse it, since they would resume it in place and truncate an archive the user asked to keep. Every other journal is still written as version 3, so an older build can finish it. A journal with `replace` is version 5 unless a later version takes over, kept archive or not: older builds would delete the person's files at the paths of entries left to do, and a restore would not put the replaced files back. A journal with `folders` is version 8, whatever else it records, `case_folders` included: older builds would finish without setting the folders. A journal with `only` is version 9, whatever else it records, `folders` included: older builds would resume it as a whole extraction and delete whatever is at the paths of the entries left out, which no check looked at when the run began. The stub a native split ZIP leaves at `<stem>.zip.hatchzip` (see [Native split ZIP](#native-split-zip)) is version 1000, which no build reads as a journal: older builds refuse it as newer, and this one only says which `.z01` it belongs to.

There is no separate "done" counter: units start at distinct offsets, so `committed_len` alone says which are finished. The journal is always replaced atomically: written to `<archive>.hatchzip.tmp`, flushed, renamed over the old one, and the directory flushed. The saved tail is written the same way through `<archive>.hatchzip-tail.tmp`. Whatever is at either temporary name first is removed, which removes a link and never what it points to, and the file is then created only where nothing exists, without following a link.

### Whose journal it is

The journal and the saved tail are plain files next to the archive, so whoever supplied the archive could have supplied them too. A resume deletes what it finds at the paths of the entries left, so a journal it trusted wrongly could make it delete the person's own files there, even in the default folder. So every extraction also records its archive and output folder in the person's profile, outside the archive's folder (`crates/core/src/chosen.rs`): `%LOCALAPPDATA%\HatchZip`, `~/Library/Application Support/HatchZip` or `$XDG_STATE_HOME/hatchzip`. A resume or restore uses a journal only when that record names the same archive and folder. A folder the app works out from the archive's name, as "Extract to folder" and the archives found inside another do, proves nothing, since a planted journal can name it as easily; one given now must match the journal's, and the record is still required. An extraction that can't be recorded is not started. Anything else is refused before a file is changed, and a resume cuts off what the last run committed only after these checks and the saved tail have passed. The record goes when the extraction completes or is restored. A journal without the record is refused whatever its format and whatever folder is named: one planted next to the archive could claim to come from a release before 0.1.6, which recorded only folders chosen with `-o` or in the app. The refusal names the progress files to delete if the person did not start that extraction.

Whatever a journal says, it can only name the archive's own volumes, none of them a link, and links inside the output folder.

## One batch

Units are processed in batches. Each batch goes through these steps, in this order:

1. **Choose the batch.** Starting from the next uncommitted unit, take units while their extracted size fits in the free space that exists right now, minus `--keep-free`. A batch holds at most 512 units and 2 GB.
2. **Extract in parallel.** Each unit is decoded by a worker thread, and every file in it is written to `<name>.hatchzip-part`, which is created only where nothing exists and never through a link; anything at that name stops the run instead (see [Rejected before starting](#rejected-before-starting)). The decoders verify CRCs as each stream ends, and HatchZip checks the written size against the size the archive declares. Each finished part file is renamed to its real name. Links are not created yet, only recorded.
3. **Flush.** The batch is forced to the physical disk: one `syncfs` on Linux, an fsync of every file and directory elsewhere (`F_FULLFSYNC` on macOS).
4. **Commit.** The journal is updated with the new `committed_len` and the batch's links.
5. **Truncate.** The archive is shortened to `committed_len`, the start of the batch's lowest unit. The freed space becomes available for the next batch.

At the end, links are created, then folders get their permissions and modified times, then the remaining archive (at most a self-extractor stub or the 7z signature header) is deleted, then the side files.

Every file and link made inside a folder changes its modified time, and a folder without write permission takes no new files, so folders are set last, deepest first, without following a link. A ZIP or 7z folder entry's header can be truncated long before the end, so before anything is extracted the folder entries are written to `<archive>.hatchzip-folders`, the same way as the saved tail. Only folders the extraction creates are listed: one already in the output is left as it was, like an existing file.

Once the links are made, the journal records `folders_left`, so a resume never makes a link again inside a folder that may no longer take new entries. A resume can also find folders already set without read or search permission, so it first gives the owner full access back, shallowest first, then sets them all again, deepest first.

## Freeing space inside a large file

A unit only frees its archive bytes when it is committed, so one 30 GB file needs 30 GB free before any of its bytes can go. Where the archive's filesystem can punch holes (free bytes in the middle of a file without moving the rest), a unit holding one file of at least 512 MiB, stored or deflated in a ZIP or any regular file in a tar, is **streamed** instead, alone, when its output doesn't fit whole in the space free at that moment:

1. Its file is written to `<name>.hatchzip-part`. Every 256 MiB of output, at the next point where decoding can restart:
2. **Flush** the part file and the folders above it.
3. **Journal the resume point**: output length, the bit of the archive decoding restarts at, and the CRC-32 so far.
4. **Punch** the archive from the start of the file's data up to the byte holding that bit. The archive's length doesn't change, and the freed bytes read as zeros.

When the file is done it is renamed and committed through the ordinary steps 3 to 5, in the same journal write that clears `resume`. The local header or tar header in front of the data is never punched, so the archive still parses on resume.

Stored data can restart at any byte. A deflate stream can restart at any block boundary, the technique of zlib's `examples/zran.c`, using the C API of zlib-rs (`inflatePrime`, `inflateSetDictionary`, `Z_BLOCK`). A boundary may fall inside a byte, so the point is recorded in bits, and the decoder also needs the 32 KiB of output before the point, which back-references reach into. That window is not stored in the journal: it is the last 32 KiB of the part file, flushed before the point was journaled.

Hole punching is detected by punching a 1 MiB scratch file next to the archive and measuring that its allocation dropped, since a call can succeed without freeing anything. Without it (FAT32, exFAT, HFS+) every unit is extracted whole, as before. 7z solid blocks are not streamed yet.

| Interrupted | State on disk | What a resume does |
|---|---|---|
| Before the first point is journaled | A part file, nothing punched | Deletes it and starts the file over |
| After the flush, before the journal write | The part file holds output past the previous point, which is still the one in force | Cuts the part file back to the previous point and decodes from there; everything it needs is still in the archive |
| After the journal write, before or after the punch | The point is durable, the bytes before it may be freed | Cuts the part file to the point and decodes from it, never reading before it |
| After the rename, before the commit | The file has its real name, the journal still holds the last point | Renames it back and continues from that point |

The rule: **the archive is never punched past the last durable resume point**, and a point is only durable once the output it vouches for is flushed. A half-streamed file is never deleted as uncommitted output. `restore` refuses an archive whose journal holds a resume point, since an entry with holes in it can't be put back. The test suite kills the process at each of the three steps of a point at several points, for a stored ZIP entry, a deflated ZIP entry and a tar entry, and around the final commit (`crates/cli/tests/streaming.rs`); a unit test resumes a deflate stream from every block boundary at levels 6 and 9 (`crates/core/src/archive/resumable.rs`).

A deflate block can be as long as its encoder likes. zlib-ng and zlib-rs write level 1 as one block, which has no point to resume from but its start; such a file frees nothing until it ends, and if the space runs out first the run stops and says how much to free. zlib-rs at levels 6 and 9 wrote a block boundary about every 300 KB of output on the unit test's data, and the ZIP entries written by the zip crate and by Python's `zipfile` in the tests above had boundaries throughout; other encoders are not measured.

## Compressed tar

A `.tar.gz`, `.tar.bz2`, `.tar.xz` or `.tar.zst` holds the whole tar in one compressed stream, and extraction walks the compressed stream from the front. So these are not split into units extracted from the end: the whole archive is one unit, extracted front to back, and the compressed bytes behind the decoder are freed by punching holes, at resume points as in the previous section. The archive keeps its length until the end, when the unit commits through the ordinary steps 3 to 5, truncating it to nothing, and the empty file is deleted.

All four formats share one tar parser (`targz::TarStream`, driven through the `Feed` trait) and differ only in their decoder: `targz::Walker` over a gzip stream, `tarbz2::Walker` over bzip2 blocks, `tarxz::Walker` over xz blocks, and `tarzst::Walker` over zstd frames.

Before anything is touched, HatchZip decodes the whole stream once. For gzip (`targz::open`), that lists the entries for the checks in [Rejected before starting](#rejected-before-starting), verifies every gzip member's CRC-32 and length against its trailer, and measures what the space check needs. For xz (`tarxz::open`), the xz container is parsed from its end first (stream footer, index, then every block header the walk reaches), since that is the only place the block extents are written; each block's CRC-32 or CRC-64 is then verified as the walk decodes it. SHA-256 checks, unknown filters, concatenated streams and dictionaries over 1 GiB are refused before anything is read for extraction. For zstd (`tarzst::open`), the frame structure is walked first (magic, header, every block header, the checksum), then every frame is decoded and its XXH64 verified; a frame that names a dictionary or a window over 1 GiB is refused before anything is decoded. A damaged archive is refused here, unchanged. The extraction then decodes it a second time. This pass reads the whole archive, so once it has run for half a second the command line shows a progress bar and the GUI the share read ("Reading archive… 37%"). Measured on an Intel Core i7-14700HX with the archive in the page cache: 4.8 s for 488.6 MB holding 1 GiB of word-like text, about 225 MB of output a second; 0.8 s for 1.07 GB holding 1 GiB of random data; 2.1 s for 23.4 MB holding 20 GiB of zeros. The GUI opens an archive once to list it and again to extract it, so there the pass runs twice before the extraction starts. A resumed run makes the same pass from its resume point, since the bytes before it may be gone, so damage found on resume also stops the run before it changes anything.

A resume point can be any deflate block boundary, the start of any gzip member, a CRC-checked bzip2 block boundary or byte-aligned stream start, the start of any xz block, or the start of any zstd frame, except inside an entry's header records. Every 256 MiB of output, at the next such point:

1. **Flush** the file being written, every file finished since the last point, and their folders: one `syncfs` on Linux; elsewhere each file is flushed as it is finished, and the folders at the point.
2. **Journal the point** in `resume`: the bit decoding restarts at, and in `resume.stream` the decoder's state, tagged with `kind`: `gzip` (whether that is a member start, the CRC-32 and length of the member's output so far, and the member's last 32 KiB of output, the deflate window), `bzip2` (stream level, combined CRC so far, and whether this is a stream header), `xz` (which block the point precedes), or `zstd` (how many frames preceded the point, so a resumed run still knows the stream had more than one). The offset in the tar and where in the tar the point falls are stored for every codec: between entries, inside a file's data (`resume.written` says how much of it is written), inside padding or data that extracts to nothing, or past the end marker. Links found since the last point go into the same write. The gzip window spans tar headers and several files, so unlike a single ZIP entry's it can't be read back from one output file; it is stored in the journal, as 64 KiB of hex. Bzip2 and xz blocks and zstd frames borrow nothing from before them, so their points need no window at all.
3. **Punch** the archive from where this run last punched up to the byte holding that bit. A run's first punch starts at 0, in case the last run stopped between steps 2 and 3. The next punch starts one overlap before that byte, which is one filesystem block on Linux, 64 KiB on macOS, and the 16-cluster unit NTFS frees sparse ranges in on Windows, so the block a filesystem that rounds inwards left behind at the end of the previous punch is covered too; it still never reaches the byte itself. A bzip2 point can fall inside a byte, which stays whole. An xz point is always a block header and a zstd point a frame header, both at a whole byte, and the punch stops before them: the header is what a resume parses, so it must stay whole.

| Interrupted | State on disk | What a resume does |
|---|---|---|
| Before the first point is journaled | Some output, nothing punched | Deletes that output, all of it still in the archive, and starts over |
| After the flush, before the journal write | Output past the point in force, which is the previous one | Deletes the files that come after that point, cuts the file the point is inside back to its recorded length, and decodes from the point |
| After the journal write, before or after the punch | The new point is durable | The same, from the new point, never reading before it |
| Around the final commit | As for every batch | As for every batch |

Bzip2 has no index, and its block signatures can start at any bit. The decoder reads compressed bytes in large chunks and looks up each 2-byte pair at an even offset in a table of the pairs either signature contains at any alignment; every signature contains such a pair, so only positions next to a match are tested bit by bit. It retains each block's raw bytes; only at a candidate does it shift whole words to byte alignment and wrap them in a synthetic one-block stream. The candidate is accepted only if that stream decodes and verifies the block CRC. A false signature inside compressed data, including one immediately after a real boundary, is ignored when decoding fails. Every combined stream CRC is checked too, including on resume. Concatenated streams, levels 1 through 9, `.tbz2` and `.tbz` aliases, and split `.tar.bz2.001` sets work. Corruption, truncation, nonzero stream padding, trailing data and a bare bzip2 file without a tar are refused before extraction. A resumed decoder starts reading at the byte containing its recorded bit and never reads the freed prefix.

An xz stream is a sequence of independent blocks, so the xz walk works block by block. Each block's filter chain is built from its own header (LZMA2 at the end, wrapped by the BCJ or delta filters the header names before it) over a source limited to that block's own compressed bytes, so a decoder cannot read into the next block. When the block's declared uncompressed size is reached, its CRC-32 or CRC-64 is read from the offset the index records and compared with the bytes just decoded; a mismatch stops the run as damage. The check bytes are read through a second reader, which is why the scan reads a few bytes per block beyond the compressed data.

A resumed run parses the container again from its end, but the blocks an earlier run punched away have no headers left. Their extents come from the index alone and they are marked as unvalidated; only the blocks from the resume point on are read whole and checked. The resume point must name a whole block whose header lies exactly at the archive byte the journal records, and the walk refuses a journal that disagrees.

A single-threaded xz (`xz -T1`) puts the whole tar in one block, so nothing can be freed while it decodes. Such an archive is refused for in-place extraction with a message naming `--keep-archive`, which extracts it and leaves the archive whole. A stream made with `--check=none` carries no block check, so damage inside a block could not be told from the original bytes before the block's archive bytes are freed; it is refused in place for the same reason and also extracts with `--keep-archive`. xz's default multithreaded mode (one block per three dictionaries of output) gives points far more often than the 256 MiB step.

Without hole punching (FAT32, exFAT) the stream is extracted the same way and resume points are still journaled, so a crash still resumes from the last one, but nothing is freed until the end: the space check asks for room for every file next to the whole archive, and `check` says why. When the output is on another disk, nothing is punched either, since it would not help there.

`restore` refuses a compressed tar whose journal holds a resume point: some of the stream may be released, and a compressed tar can't be rebuilt from what is left. Before the first point nothing was released, so restore removes the partial output and the journal and leaves the original archive.

The space check counts, for the stream, the highest the files written so far ever run ahead of the compressed bytes consumed, over every point the scan met; plus one step; plus the most file output the scan saw between two consecutive points, since a step can only end at a point; plus a read buffer and a margin at each end of the punched range; never more than all the files. Links are made at the end, once the archive is gone. The scan meets exactly the points the extraction will, since both decode from the same place with the same buffer sizes.

Measured on an 820 MiB tmpfs holding a 385.9 MB `.tar.gz` made by GNU tar 1.35 and gzip 1.13 (`-6`) from 501.1 MB in 2,016 entries (seven 50 MB random files, six 25 MB text files, 2,000 small JSON files), with 473.9 MB free: GNU `tar -xzf` ran out of space. `hatchzip check` asked for 400.2 MB plus the 5 MB kept free; during the extraction the lowest free space, sampled every 10 ms, was 111.8 MB, a peak of 362.1 MB. It finished in 1.0 s with 351.6 MB free, as the check said, and every file's SHA-256 matched. With punching disabled (`HATCHZIP_NO_PUNCH`, debug build) the check asks for 508.2 MB and refuses on that disk; on a 1000 MiB tmpfs that run peaked at 508.2 MB.

Measured on an Apple M4 with the archive in the page cache and the release build: a 15.7 MB `.tar.xz` made from 133.9 MB of word-like text in 14 entries by `tar -cf - | xz -T4 -6 --block-size=8MiB` (xz 5.8.4; one stream, 16 blocks, CRC-64). `check` asked for 133.9 MB; the extraction took 1.48 s, about 90 MB of output a second, and every file matched. Killed 0.7 s into a run, the resumed run finished with the same tree. A one-block archive from `xz -T1` was refused in place, naming `--keep-archive`, and extracted with it, leaving the archive whole.

Measured on an Apple M4 with the archive in the page cache and the release build: a 124.3 MB `.tar.zst` made from a 190.8 MB tar in 2,008 entries (four 25 MB random files, four 20 MB text files, 2,000 small JSON files) by pzstd 1.5.7 (`-p 4`; 23 frames, each with a skippable frame in front, XXH64). `check` asked for 196.9 MB, more than the output because the plan counts a step and the most file output between two points. The extraction took 9.7 s, of which 0.19 s was user time and 1.6 s system time; the rest is flushing 2,008 files on APFS. Every file matched. The same tar as one frame from `zstd -3` is refused in place, naming `--keep-archive`, and extracts with it, leaving the archive whole.

Measured on an Intel Core i7-13620H (Windows 11, plugged in, power mode Best performance) with a Micron 2500 NVMe volume formatted as NTFS, using the MSVC release build and the archive in the page cache: a 578.9 MB `.tar.bz2` made with Git Bash's bzip2 1.0.8 (`/mingw64/bin/bzip2 -9`) from a 1074.3 MB tar holding 1 GiB in 1,008 files (random data, text and 1,000 small JSON files). Five rounds ran every command back to back, with fresh archive copies written and flushed before each round; medians, with the range in brackets: `bzip2 -dc` with its output discarded 29.0 s (28.8 to 29.7), Windows `tar -xf` (bsdtar 3.8.9 with libbzip2 1.0.8) 31.8 s (31.7 to 32.2), `hatchzip check` 35.5 s (34.5 to 39.9) and `hatchzip extract --yes` 77.1 s (71.9 to 78.7). The Rust bzip2 decoder HatchZip uses (`libbz2-rs-sys` 0.2.5) took 32.0 s on its own in three separate rounds, so the check adds about 10% to it for finding and verifying block boundaries. The extraction decodes the archive twice, once to check it before anything is touched and once to extract; writing the files is a small part of it, since the same tar as `.tar.gz` extracts in 3.0 s and Windows tar unpacks it uncompressed in 0.9 s. 7-Zip 26.01, which decodes bzip2 on several cores, took 18.4 s to unpack the `.tar.bz2` to a `.tar` and that to files. HatchZip used `--keep-free 0` and a fresh archive copy for every extraction, and every extracted file in every round matched its source SHA-256.

On the same machine, on a 1.66 GB NTFS virtual disk holding the same 578.9 MB `.tar.bz2`, with 1,063.8 MB free: Windows `tar -xf` ran out of space. `hatchzip check --keep-free 5MB` asked for 767.3 MB plus the 5 MB kept free; during the extraction the lowest free space, sampled every 10 ms, was 548.4 MB. It finished in 72.3 s with 568.8 MB free, as the check said, and every file's SHA-256 matched.

`crates/cli/tests/tarbz2.rs` checks real bzip2 archives, both false-signature fixtures, corruption and combined CRC failures, split sets, keep-archive and restore, and crashes at every durable-point step. Unit tests in `tarbz2.rs` resume at every reported block boundary and stream start with a reader that refuses any read before the durable point.

pax global headers, which `git archive` writes at the start of every tarball, are skipped, in plain tar as well.

`crates/cli/tests/targz.rs` kills the process at each of the three steps of a point at several points, repeatedly within one run, around the final commit, in multi-member and split archives and in archives from GNU tar, gzip and pigz, and checks after each crash that nothing past the journaled point was touched and, where `HATCHZIP_EXPECT_PUNCH` is set, that the space before it was given back. Unit tests in `resumable.rs` resume a multi-member gzip stream from every point it reports and decode it with input buffers down to one byte. `crates/cli/tests/tarxz.rs` does the same for xz: 1 MiB blocks from `lzma-rust2`'s `XzWriter`, every crash step, repeated crashes inside one entry (a resume point inside the big file, at a block boundary), a damaged block or container, damage found on resume, the space plan with and without punching, keep-archive and restore, SHA-256 checks, concatenated streams and a single-block archive. `crates/cli/tests/tarzst.rs` does the same for zstd: frames written by the `zstd` crate, every crash step, damage and truncation, the space plan with and without punching, keep-archive and restore, a stream with no checksums, concatenated frames with a skippable frame between them, and the real `pzstd` fixture.

## RAR

RAR support is the `rar` cargo feature, on in the release builds and off by default; see [the format notes](formats.md#dependency-licenses). A build without it refuses a RAR archive before anything is touched.

A RAR archive that is not solid stores its files one after another, each header followed by the file's data, like tar. A volume set (`game.part1.rar`, `game.part2.rar`, ... or `game.rar`, `game.r00`, ...) is not one archive cut into byte ranges, as a `.7z.001` set is: each volume is a complete RAR file with its own headers, and a file that doesn't fit is split over consecutive volumes, its header repeated in each piece. `Storage` joins the volumes as it does any split set, and every file is a unit that starts at its first header. So the archive is truncated behind each committed batch exactly as tar is, and a volume is deleted once the truncation point falls before it. A split file belongs to the volume it starts in, so the volumes holding its later pieces stay until all of it is committed. What is left is always a prefix of the set whose headers are untouched, and the last volume left simply ends after a file, without its end of archive header, which UnRAR reads like any other.

`archive/rar.rs` reads the headers of every volume itself (RAR 5 and RAR 4, with their checksums) before anything is touched, as tar does. Nothing needs to be saved first: there is no central index and every volume carries its own headers, so the saved tail is empty. A resumed run reads the headers of what is left, up to where the last commit cut it, and finds exactly the units still to do. Before the first run starts, UnRAR lists the set too and every file's name is compared with the one read here, since extraction finds each file by the name UnRAR reports; a name UnRAR reads differently is refused then, not halfway through. Names are read in full, past the 1023 characters of UnRAR's fixed buffer, and a `\` in a RAR 5 name, where it is part of the name rather than a separator, is written as `_` on every system, as WinRAR does on Windows.

UnRAR is driven through its C interface and does the decoding only. It finds a file only by reading every header before it, so a batch of RAR units is decoded on one thread, lowest file first, by one archive handle that walks forward from the volume the lowest file starts in (the format says so with `Format::serial`). A helper thread runs UnRAR and pushes each file's data through a bounded channel to the reader the engine's sinks take. Only one archive handle is open at a time, since UnRAR keeps state in globals and is not documented as safe to use from several threads at once, and the handle is closed before the batch commits, so nothing holds a volume open while it is truncated or deleted.

A stored file that lies whole in one volume is plain bytes at a known offset, so it is streamed like a tar entry ([above](#freeing-space-inside-a-large-file)), with its CRC-32 checked. Inside a compressed file there is no resume point: UnRAR can't save its decoder's state.

A solid archive compresses every file together with the ones before it, so it decodes only front to back in one pass. It could only be freed once all of it is out, and since UnRAR can't save its state, a crash would have to start over with part of the archive possibly gone. So it is not extracted in place: it is one unit holding every file, extracted only while the archive is kept (`--keep-archive`), and refused in place before anything is touched, with a message that says so.

Passwords are proven before anything is touched, as for ZIP. A RAR 5 file carries a 64-bit check value derived from its password with PBKDF2-HMAC-SHA256; HatchZip derives it from the given password and compares, for every distinct salt in the archive, without decoding anything. RAR 4 has no check value: a wrong password only shows in the CRC-32 at the end of a file, so the smallest encrypted file with data is decoded whole into nothing, and the command line says so when that file is 64 MiB or more.

An archive made with "Encrypt file names" (`rar -hp`) encrypts its headers as well, so nothing of it can be read without the password, not even its list: opening it without one asks for it, as for a 7z with an encrypted header. `archive/rar/crypt.rs` decrypts the headers as UnRAR does (`crypt3.cpp`, `crypt5.cpp`, `ReadHeader15` and `ReadHeader50` in `arcread.cpp`), and the same parser reads them:

- RAR 5 puts an archive encryption header right after the signature, in the clear: a salt, the log2 of an iteration count, and usually a password check value. Every header after it is preceded by a 16-byte IV and encrypted with AES-256-CBC, under the key PBKDF2-HMAC-SHA256 derives from the password and the salt. A wrong password fails the check value at once; without one, it fails the checksum of the first header.
- RAR 4 says so with a flag in its main header, which stays in the clear. Every header after it is preceded by an 8-byte salt and encrypted with AES-128-CBC; the key and IV come from RAR 3's derivation, 2^18 rounds of SHA-1 over the password (in UTF-16) and that salt. That SHA-1 keeps a quirk of RAR 2.9, which rewrites the input buffer of a whole 64-byte block it hashes, so a password of 29 characters or more only works if it is reproduced. Keys are kept by salt, and RAR 6.24 writes the same salt in front of every header of a set, so the derivation runs once. A wrong password fails the checksum of the first encrypted header; so does damage to it, which is then reported as a wrong password, as UnRAR does. Once one header has passed, a header that fails is damage.

Either way, a header is padded to a whole number of 16-byte blocks. Every offset is the real one on disk: a file starts at the IV or salt in front of its header, which is where a truncation cuts, and its data starts after the padding. The volumes of a set must agree on whether their headers are encrypted, as UnRAR requires. UnRAR gets the password for its own listing too, so every name is still compared with what it reads. The file data of such an archive is encrypted as well, and proven as above.

`restore` refuses an archive with encrypted file names: it takes no password, and without one it can neither list what is left nor encrypt the end of archive header it would append. Such an extraction can only be completed, with the password.

Refused before anything is touched: symbolic links, hard links and file copies, dictionaries over 4 GB (UnRAR refuses them by default, and decoding one needs that much memory), compression versions UnRAR doesn't know, a set with a volume missing or out of order, a stray volume after the last one (the last says no more follow), and any header that fails its checksum, as damage (exit 4).

`restore` appends an end of archive header, saying no volume follows, to the last volume left, in that volume's format; everything before it is untouched files with their headers. Archives with encrypted file names are refused, as above.

Measured on a 192 MiB tmpfs holding a 146.5 MB RAR 5 set made by RAR 6.24 (`-m3 -v40m`, four volumes) from 190.2 MB in 512 files (seven 20 MB random files, five 10 MB text files, 500 small JSON files), with 54.8 MB free: UnRAR 6.24 stopped with a write error (exit 5). `hatchzip check` asked for 45.6 MB plus the 5 MB kept free, where freeing a whole volume at a time asked for 129.4 MB; during the extraction the lowest free space, sampled every 10 ms, was 5.3 MB, a peak of 49.5 MB. It finished in 0.61 s with 9.3 MB free, as the check said, and every file's SHA-256 matched. The same files as one 146.4 MB `.rar` on the same disk: the check asked for 45.7 MB, where a single volume freed as a whole asked for 192.1 MB; the peak was 43.8 MB, in 0.45 s, every file matching.

`crates/cli/tests/rar.rs` extracts sets made by RAR 6.24 (RAR 5 and RAR 4, with passwords, with encrypted file names in one volume and in several, solid, and with quick open data, a recovery record and a comment) and archives written by the test itself (stored RAR 5 and RAR 4, single files and sets, hostile names, files over many volumes, an 8 MB stored file). It kills the process at both crash points after every number of commits a run makes, for RAR 5 and RAR 4, single files and sets; checks after each commit that what is on disk is exactly what the journal says is left and that it shrank; kills a streamed stored file at each step of a resume point and checks its space was given back; and checks that solid archives, wrong and missing passwords, hostile names, missing and stray volumes and damaged headers are refused with every volume intact. `crates/cli/tests/no_rar.rs` checks the refusal of a build without the feature.

## Crash safety

Each step can be interrupted. The order above makes every interruption recoverable:

| Interrupted during | State on disk | What a resume does |
|---|---|---|
| Choosing or extracting | Some part files or finished files exist, the journal doesn't list them, the archive is intact | Deletes those files (nothing was at their paths when the run started, or it was moved aside first, so they are HatchZip's) and extracts the batch again |
| Flushing | Same as above | Same as above |
| Committing | The atomic rename either happened or not | Either case above or below |
| Truncating | The journal lists the batch, the archive is still longer than `committed_len` | Truncates the archive, continues with the next batch |
| Creating links at the end | All units committed | Recreates every link, replacing any that exist. A link that can't be made (a folder in its place, which only an extraction started by a release without the checks in [Rejected before starting](#rejected-before-starting) can lead to, or a link on its way) stops the run with every file extracted; the error lists each such link and why, and the journal keeps them. Once what is in the way is moved, a resume makes them and finishes. Nothing is ever created through a link. |
| Setting folders at the end | All units committed, links made | Sets every saved folder again, then finishes |
| Deleting the archive and side files | The archive is gone, the journal is still there | Recreates the links, sets the folders and removes the side files |

The rule behind the table: **the journal never claims a file before it is durable, and the archive is never truncated past a unit before the journal claims it.**

The test suites kill the process at steps 3 and 5 at many positions for every format, including split archives with volume boundaries inside entries, and check that the resumed run produces identical output (`crates/cli/tests/extract.rs`, `crates/cli/tests/formats.rs`). [`scripts/pull-the-plug`](../scripts/pull-the-plug/README.md) runs the same kind of test on a real machine with a release build: it kills an extraction at random moments, or waits for a power cut or a pulled USB cable, resumes it, and checks every file against a SHA-256 manifest made before the archive was packed.

## Keeping the archive

`--keep-archive` (in the app, clearing "Remove the archive during extraction"; in the right-click menu, "Extract here (keep archive)") is a normal extraction through the same engine: the same units, batches, part files, checks, flushes and journal commits, so path safety, collisions, CRCs, passwords and resuming work exactly as above. What changes:

- **Nothing in the archive changes.** The journal records `keep`, and from the moment it is written the archive's `Storage` is protected: truncating, punching, writing and deleting all refuse, so no code path can change a kept archive even by mistake. A commit (step 4) still advances `committed_len`, but only as a record of progress; step 5 is skipped. Nothing is streamed or punched, as for an output on another disk. At the end, links are made and only the journal and the saved tail are deleted.
- **The space check counts every file.** The replay runs as if the output were on another disk: each unit adds its files and frees nothing, plus the saved tail. That is the whole output, rounded up to 4 KiB per file, plus the archive's index, and it is what `check --keep-archive` reports. When it does not fit but extracting in place would, `check` and the app say what extracting in place requires. When planning in place, they mention when keeping the archive would fit too.
- **Resuming keeps keeping.** A resumed run follows the journal, whatever it is asked: an extraction that keeps the archive goes on keeping it, and one that started in place cannot switch to keeping it, since part of the archive is already gone. That refusal happens before the archive is opened for writing, so it doesn't even finish a truncation the last run left pending. On resume the archive must still have its original length, or the run stops without reading it.
- **Restore discards.** `restore` on a kept extraction has no index to rebuild: it deletes uncommitted output, including an open streamed file whose original is still in the kept archive, then the journal, the saved tail and the saved folders. Files already committed stay. The app shows no "Restore archive" for such a run.

The interruption table above holds with one row fewer: a crash after the journal write leaves nothing pending. `crates/cli/tests/keep.rs` extracts ZIP, 7z (solid and not), tar, `.tar.gz` and split ZIP, 7z and `.tar.gz` sets while keeping them, checks that every volume is byte for byte unchanged, then extracts the same archive in place and compares both outputs with the source. It kills kept runs at both commit points and, for a `.tar.gz`, at each step of a resume point, resumes them without `--keep-archive`, and checks the archive is unchanged after the crash and after the resume. `HATCHZIP_FREE` (debug builds only) sets the free space so the suite can put a disk between the two plans.

## Extracting some entries

`--only` (in the app, "Extract selected…") extracts the entries at the paths given and everything inside the folders among them. Truncating the archive would destroy the entries left out, so a selection is extracted only while the archive is kept: `session::begin` refuses one without `keep` before the journal is written, and `Run::execute` refuses a job with a selection whose journal does not keep the archive. Everything in [Keeping the archive](#keeping-the-archive) applies, protected storage included.

`Job::select` runs on a fresh archive, after the layout checks have seen every entry, and before the path, link and collision checks, which then see only what is selected (the case check still goes by every entry, which only refuses more). A path that names no entry is refused there. Units with nothing selected are dropped from the job, and the items of the units left are only those selected, so the space plan, the existing files, the saved folders, the uncommitted output and the final check after each batch all count the selection alone. A unit that holds both kinds, such as a solid 7z block, the 7z unit of folders and empty files, or a solid RAR, is kept whole for its decoder, which hands every entry to the sink in order; the sink reads the ones left out to their end, so their checksums are still verified, and writes nothing. A compressed tar is walked the same way, skipping the entries left out.

A native split ZIP takes a selection like any other set. A kept set is never cut, so no part is shortened or deleted, and the journal is version 9 with format `split-zip`, `keep` and `only` all at once; the loader requires `keep` for version 9 whatever the format, so no journal can resume a selection that cuts a part. The stub at `<stem>.zip.hatchzip` is written and removed as for any extraction of the set.

A hard link is made at the end from its extracted target, so selecting one adds its target to the selection. A symbolic link is extracted as it is; its target need not be selected, and it never reaches outside what it names.

The selection is recorded in the journal's `only`, and `Job::resume` applies it again, so a resume continues the same entries whatever it is asked, and a restore discards only their output. Refusing to resume would have been simpler only in appearance: the journal already exists by then, and a restore, which deletes uncommitted output, would have needed the selection anyway, or it would delete files at the paths of entries that were never extracted. A resume that names other entries is refused before the archive is opened for writing. No resume point is journaled during a selection: in a compressed tar, a point can fall inside an entry left out, which the run never writes. A crash there starts the stream over, deleting the selected files it wrote first, as for any uncommitted batch; the archive is kept, so nothing is lost. `crates/cli/tests/only.rs` extracts selections from ZIP, 7z (solid and not), tar, `.tar.gz`, `.tar.xz`, split sets (a native split ZIP among them) and RAR (volume sets and solid), checks the output byte for byte and every volume unchanged, refuses paths that are not in the archive with nothing written, kills runs at both commit points and inside a `.tar.gz` stream just past an entry left out, and resumes them.

## Replacing existing files

A resume deletes whatever it finds at the paths of uncommitted entries, which is safe only because the run put it there. So by default a file or link at the path of any entry refuses the extraction before anything is touched. With `--replace` (in the app, "Replace" when it asks), `crates/core/src/replace.rs` clears those paths before the first entry is extracted:

1. When the journal is written, it records `replace` without `moved`. Until `moved` is set, the run has extracted nothing, so a resume deletes nothing at the paths of entries (`Job::uncommitted` returns nothing) and the space check counts nothing there as freed.
2. At the start of the run, every file or link at the path of an entry left to do is renamed into `<output>/.hatchzip-replaced/`, under the same relative path. A rename on the same filesystem copies no data and needs no space, and it moves a link itself, never its target. A resume repeats this step: a file already moved is no longer at its path, so it moves once.
3. The renames are flushed (one `syncfs` on Linux, every folder involved on macOS and Windows), then the journal is saved with `moved`. From here on the run is an ordinary one: every path of an entry was empty, so whatever a crash leaves there is HatchZip's.
4. Once every unit is committed and the links are made, the files the person chose to keep go back. For "Skip" (`--skip-existing`), each is renamed from the folder over what was extracted at its path. For "Keep both", the extracted file is first renamed beside it, to `name (2).ext` or the first such name not taken, then the kept one is renamed back. Each step is a rename a rerun finds done or not, so a crash in the middle finishes on resume; nothing is deleted until every kept file is back.
5. Then the folder is deleted, before the journal, so a crash in between finishes the deletion on resume.

The choices are in the journal's `replace.keep` and `replace.both`, as paths relative to the output, each checked to stay inside it when the journal is loaded. A journal with choices is version 6, or 7 with `case_folders`, or 8 with `folders`: an older build would finish it by deleting the files the person chose to keep, so it refuses it.

The replaced files keep their space until step 5, so the space check is the same as for an empty folder. Refused before anything is touched, besides the usual: an archive with an entry named `.hatchzip-replaced` at its root (ignoring case), a `.hatchzip-replaced` already in the output folder (an earlier restore can leave one), a replaced path that would become longer than the system allows inside the folder, and replaced paths that differ only in case, or sit in folders that do, unless the output folder is known to keep such names apart: the folder of replaced files takes after the output, however the folders they are in now behave.

`restore` first saves the journal with `moved` cleared, so an interrupted restore never deletes a file it put back, then moves every replaced file back to its path if nothing holds it. After an extraction in place, a committed entry's file is the only copy of that entry, so the file it replaced stays in the folder and restore reports how many did; the folder is deleted when none do. After an extraction that keeps the archive, the archive still holds every entry, so each replaced file goes back over the extracted one. `crates/cli/tests/replace.rs` kills runs while moving files aside and at both commit points, resumes them, restores them, and checks every replaced file byte for byte.

## Restore

`hatchzip restore` turns a half-extracted archive back into a normal one, for when an extraction should stop for good. What is left of the archive is the first `committed_len` bytes of the original, and those hold exactly the units not yet extracted, untouched. Only the index is missing, so restore appends a new one after them. Nothing below `committed_len` moves, so it needs only the free space the new index takes. Files already extracted stay in the output folder. Restore never needs the saved folders, so it works with `<archive>.hatchzip-folders` deleted or damaged, where a resume refuses.

| Format | What restore writes |
|---|---|
| ZIP | A central directory holding the saved records of the entries left, copied as they are (their local header offsets still point at the same bytes), then the end records, with ZIP64 records when the original had them or the counts or offsets need them. A self-extractor stub stays in front, and the offsets keep whatever convention the original used. |
| 7z | A new header for the blocks left, which are the first ones, right after the signature header, and their files. It is encoded by sevenz-rust2's writer, which is handed each block raw and writes nothing for it, since the block already sits where the writer would put it. The signature header is rewritten to point at the new header. |
| tar | Entries for hard links already cut off whose targets are still in the archive, then the two zero blocks that end a tar archive. |
| RAR | An end of archive header in the last volume left, in its format (RAR 5 or RAR 4), saying no volume follows. |
| Native split ZIP | The saved records of the entries left, copied as they are (their disks and offsets still point at the same bytes), then end records naming the last disk, with ZIP64 records when the original had them or a value needs them. When the cut still falls inside the `.zip`, they are appended there. Otherwise the `.zip` is gone, and they become a new `.zip` of their own, the disk after the part the cut falls in, created only where nothing is at that name: every reader opens a set from its `.zip`, and an index alone on the last disk is a valid split ZIP. Nothing is renamed, so every path the journal records keeps its meaning, and undoing the new part is deleting it, as for any part past `committed_len`. |

The steps, in order:

1. Undo any earlier restore that was interrupted (below), and finish a truncation a crashed run left pending, so the archive is exactly `committed_len` bytes.
2. Build the new index in memory. Anything restore refuses, it refuses here, before writing.
3. Delete output a crashed batch wrote but never committed, as a resume does, since those entries are still in the archive. Create the links the journal holds for entries already cut off.
4. Save the journal with a `restoring` field holding the bytes step 6 will overwrite.
5. Append the new index at `committed_len` and flush it, or for a native split ZIP whose `.zip` is gone, create the new `.zip` and flush it and its folder.
6. Overwrite the bytes below `committed_len` that change (only the 7z signature header) and flush them.
7. Open the result as a fresh archive with the same parsers extraction uses and check that it lists exactly the entries left. If it doesn't, undo and stop.
8. If the extraction replaced files, move them back (see [Replacing existing files](#replacing-existing-files)).
9. Delete the journal, then the saved tail.

Any run that opens an archive whose journal has `restoring` set, `restore` and `extract` alike, first cuts the archive back to `committed_len`, including a volume the new index made longer than it was, and puts back the bytes the field holds. So an interrupted restore can be run again, or the extraction continued instead. The journal goes before the tail because a journal without its tail can't be loaded; a tail left behind by a crash between the two is never read again. The test suite kills restore after steps 5 and 6 for every format and checks both ways on (`crates/cli/tests/restore.rs`).

## The space check

Before anything is written, HatchZip replays the whole extraction one unit at a time, counting what each step adds (the unit's files, each rounded up to a 4 KiB block) and what it frees (the unit's span in the archive), plus the saved tail written at the start. The highest point of that running total is the free space the run needs. HatchZip refuses to start unless the disk has that much free plus `--keep-free`.

A unit that can be streamed counts at most one step of output (256 MiB) plus a 1 MiB read buffer, plus what the filesystem may keep allocated at each end of a punched range (64 KiB, 1 MiB on NTFS, 16 MiB on ZFS, 128 MiB on btrfs, whose extents are freed whole), plus how far its output outgrows its compressed data, never more than the whole unit. For deflate that last part is bounded by its value at the end, since encoders fall back to stored blocks rather than expand data, with a 1/1024 margin for block headers. Measured on a 950 MiB tmpfs holding a ZIP with one 600 MiB entry and three small ones: stored, the check asked for 269.6 MB where the previous release asked for 629.1 MB and refused, and the lowest free space seen while it ran (sampled every 10 ms) was 98.5 MB of 367.0 MB, a peak of 268.5 MB; deflated (mostly incompressible data, 498.1 MB archive), it asked for 401.3 MB against 629.1 MB, and the peak was 324.4 MB. Both finished with the file byte-identical.

The real run never needs more than the check promised: it uses larger batches only when there is room for them, since each batch is sized against the free space measured at that moment. If something else on the machine fills the disk during the run, HatchZip stops before the next unit, saves its progress, and says how much space to free.

When the output folder is on a different disk from the archive, freeing the archive does not help the output disk, and the check says so.

## Rejected before starting

These are refused while the archive is still untouched:

- Encrypted entries or blocks (not supported yet).
- Paths that resolve outside the output folder (`..`, absolute ZIP paths, drive letters). Leading slashes in tar names are dropped, as tar itself does.
- Two entries with the same path. For ZIP the names are read from the central directory itself, since the zip library keeps only the last of several entries with one name.
- Entries that can't all be created where they say: a file or link at a path where another entry needs a folder (`d` as a symlink next to `d/inner.txt`), which includes any entry inside a link, and a tar hard link to anything but a file in the archive. Links are made at the very end, once the archive is gone, so such an archive would otherwise fail only after it was consumed.
- Either of these between paths that differ only in case, unless the folder where the names meet is known to keep them apart. Elsewhere they would be one file, and would race inside a parallel batch. The nearest existing folder decides, since new folders take after it, and it can be a mount of its own. On Linux, btrfs always keeps them apart, ext4, f2fs and tmpfs do in a folder that reports no casefold flag, and XFS does unless it was made with ASCII case-insensitive names. On macOS, APFS and HFS+ volumes are asked, and only paths in plain ASCII qualify, since both treat names equal after Unicode normalization as one file even when case-sensitive. Any other filesystem, and Windows, stays refused, as does an archive with such names in over 1000 folders. `list` and `test` write nothing, so they don't ask.
- ZIP entries whose bytes overlap other entries. Overlapping archives are a known zip bomb technique, and truncating one entry's span would destroy another's data.
- tar entry types HatchZip can't create safely: device files, FIFOs, sparse files.
- 7z anti-items (deletions recorded by archive updates).
- In a `.tar.gz`: damage anywhere in the stream, a gzip member whose CRC-32 or length doesn't match, data after the end of the tar or after the gzip stream other than zeros (it would be lost with the archive), and header records over 1 MiB.
- In a `.tar.xz`: damage anywhere in a block, a block whose CRC-32 or CRC-64 doesn't match, a container the index or footer can't be read from, blocks that don't decode to their recorded sizes, SHA-256 or unknown block checks, unknown filters, blocks using an LZMA2 dictionary over 1 GiB, more than one xz stream in the file, and, for in-place extraction, a single-block archive or one made with `--check=none` (`--keep-archive` extracts both).
- Gzip, bzip2 and zstd files that don't hold a tar, xz files whose stream doesn't hold one, and compressed tar other than gzip, bzip2, xz and zstd.
- In a `.tar.zst`: damage anywhere in a frame, a frame whose XXH64 doesn't match, a frame that doesn't decode to its declared size, a frame that names a dictionary, a window over 1 GiB, and, for in-place extraction, a single-frame archive or one whose frames carry no checksum (`--keep-archive` extracts both).
- In a native split ZIP: a part missing, a stray part after the last, the last part on its own, an empty part, an end record and a ZIP64 end record that disagree, an offset outside its part, a central directory that doesn't end where the end records begin, an encrypted central directory, and a local header or data descriptor that disagrees with the index; see [Native split ZIP](#native-split-zip). In a ZIP that is one file, an end record or a record that names another disk.
- In RAR: solid archives (unless the archive is kept), links, dictionaries over 4 GB, a volume missing or a stray one after the last, names UnRAR reads differently, a wrong password, and headers that fail their checksum (see [RAR](#rar)). Without the `rar` feature, every RAR archive.
- A file or link at the path of an entry, so that a resume can safely delete anything it finds for uncommitted units, unless the run replaces existing files (see [Replacing existing files](#replacing-existing-files)). A folder where the archive has a file, a file where it needs a folder, and a link on the way to any entry are refused either way.
- An archive, or one volume of a set, with another hard link, unless the archive is kept. Shrinking a file shrinks it under every name it has, so the other name would be emptied.
- Anything at the name an entry's file is first written under, `<name>.hatchzip-part`, replacing files or not: it would be in the way, and a resume would delete it as its own. An entry whose name, or the name of a folder on its path, ends in `.hatchzip-part`, ignoring case, since it would share that name with another entry's file.
- An entry whose name, or the name of a folder on its path, ends in `.hatchzip`, `.hatchzip-tail` or `.hatchzip-folders`, ignoring case. A resume trusts progress files of those names for the archive next to them, so an archive must not be able to bring any. The archives found inside another are not offered when progress files are next to them.

## Packing

`hatchzip pack` (`crates/core/src/pack/`) is the other half of the round trip: it makes a ZIP from a folder, which HatchZip later extracts in place. It has two modes, and one of them must be named. With `--keep-source` the folder is left unchanged, so the run needs free space for the whole archive. With `--remove-sources` each file is removed once it is safely in the archive, so a folder larger than the free space can be packed; see [Removing sources](#removing-sources). Either way, an archive on the same disk as its files is a single copy of them.

`pack::plan` walks the folder and refuses whatever it can before a byte is written: an archive inside the folder or one that already exists, a drive root, a mount point, system folders and the home folder taken whole (`platform::system_folders`), another drive mounted inside, devices, pipes and sockets, junctions and reparse points other than symbolic links, cloud placeholders (`platform::special_file`), non-UTF-8 names, names ending in a HatchZip suffix that extraction refuses, and names that would not come back under the same name. HatchZip's reader, like the zip crate and Windows tools, takes `\` for a separator and `:` for a drive, so a file named `a\b.txt` would come back as a folder and `..\x` would be refused as a traversal; names that `platform::name_problem` rejects on this system are refused as well. Symbolic links are stored as their target text and never followed; those that point outside the folder are stored too and listed. The plan counts the most space the archive can take: every file stored, or at deflate's worst. zlib's bound covers levels 2 to 9; level 1 is zlib-rs's fast encoder, which grows noise by about 5.5% (33,554,432 bytes came out as 35,389,397), so its bound adds an eighth.

`pack::writer` is HatchZip's own ZIP writer rather than `zip::ZipWriter`, because removing sources needs to write entries at offsets it controls, cut back to a committed length after a crash, and write the central directory from a journal. Each local header is written first and its CRC and sizes patched in once the data is written, so no entry has a data descriptor and every size is where in-place extraction looks first. A file whose deflate output is larger than itself is written again stored. ZIP64 sizes go into the local header whenever the file's worst case could pass 4 GiB, and the end records switch to ZIP64 by size, offset or entry count. The modification time goes in the extended timestamp for 1970 to January 2038, which other readers take as signed 32 bits, and in the NTFS field outside that, besides the MS-DOS time.

`pack::pack` writes to `<archive>.hatchzip-pack-part`, locked with `File::try_lock` from creation until the archive has its name, so a second run on the same output refuses instead of removing it. When the entries and the central directory are written, the file is flushed and read back twice through the same handle: the zip crate must list every entry under its name, and `archive::read_back_zip`, the listing extraction uses, must give every entry the path and kind it was packed from. Only then is it renamed with `platform::rename_no_replace` (`renameat2` with `RENAME_NOREPLACE` on Linux, `renamex_np` with `RENAME_EXCL` on macOS, `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` on Windows, and a hard link where the file system has none of them), so a file that appeared at the archive's name in the meantime is never replaced. Any failure, a full disk or Ctrl+C removes the temporary file. A leftover from a run that crashed is removed by the next run, under the same lock, only if it is empty or starts with a ZIP local header; anything else at that name refuses the run. Extraction refuses entries ending in `.hatchzip-pack-part` or `.hatchzip-packing`, and `.hatchzip-pack` is among the progress suffixes, as the journal of a pack that removes its sources.

`crates/cli/tests/pack.rs` packs a sample tree (unicode names, empty files and folders, odd modes, links, times before 1980) stored, at levels 6 and 9, and with every ZIP64 field forced by the debug knob `HATCHZIP_PACK_ZIP64`, extracts each archive in place and compares SHA-256, mode and time of every file, every folder and every link. It packs 65,536 entries to check ZIP64 by count, kills a run with `HATCHZIP_PACK_CRASH_AFTER` and checks no archive has the final name, and checks each refusal writes nothing. A file over 4 GiB is covered by an ignored test run by hand.

### Removing sources

`pack --remove-sources` (`crates/core/src/pack/remove.rs`) removes the person's own files, which may exist nowhere else. So it is never the default, it asks before it starts (`--yes` answers for a script), and everything below leans towards refusing, stopping and keeping the file. The rule:

**A source file is removed only after its compressed bytes are in the archive and flushed to disk, read back, decoded and compared byte for byte with the file, and the journal that records them is flushed too. At any crash, every file is still in the folder unchanged, or committed in the archive, or both.**

This mirrors extraction's rule with removing a source in the place of truncating the archive.

#### Files

| File | Holds |
|---|---|
| `<archive>.hatchzip-packing` | The archive while it is packed. Created only where nothing exists, never through a link, and locked with `File::try_lock` for the run. It gets the archive's name once it is complete. |
| `<archive>.hatchzip-pack` | The journal, JSON, replaced atomically as the extraction journal is (`.tmp`, flush, rename, flush the folder). |
| A record in the person's profile | The archive and the folder, in `packs/` next to the extraction records (`crates/core/src/chosen.rs`). |

The archive is not written under its own name: without its index it is not a ZIP yet, and a reader that searches from the end could take a ZIP stored inside it for the whole archive. It is not written under `.hatchzip-pack-part` either, the name a pack that keeps its sources uses, since the next such run removes a leftover there. `session::locate` refuses a path ending in `.hatchzip-packing`, so `extract`, `check`, `list` and `test` never open one, and a pack that keeps its sources refuses an archive with a journal or an unfinished file next to it.

A resume removes files, so it follows a journal only when the profile record names the same archive and folder, for the reason in [Whose journal it is](#whose-journal-it-is). A journal without the record is refused and nothing is removed. A pack record and an extraction record are kept apart, so neither vouches for a journal of the other kind.

#### The journal

| Field | Meaning |
|---|---|
| `kind`, `version` | `hatchzip-pack` and 1. A journal of another kind or a later version is refused |
| `source`, `archive` | The folder, canonical, and the archive's name once it is complete |
| `method`, `level` | Compression, which a resume goes on with whatever it is asked |
| `committed_len` | The archive's length after the latest commit. Everything past it is an uncommitted batch, whose sources were never touched |
| `entries` | Per committed file or link: name, local header offset, method, compressed size, size, CRC-32, mode, modified time, whether the header holds ZIP64 sizes, and the source's identity when it was read (size, modified and change time, file ID, volume). The identity is a record only |
| `folders` | Every folder with its mode and modified time as they were before anything was removed, since removing a file changes its folder's time. Their entries are written at the end |
| `kept` | Committed entries whose source was left in the folder, with why, and whether the source held the entry's bytes when it was compared |
| `done`, `final_len` | The folder entries and the central directory are written and flushed, and the archive is this long. Only its name, the emptied folders and the journal are left |
| `restoring` | `pack --restore` was started. From then on the pack is only ever undone |

When it is loaded, every name must be a path below the folder, the entries must not overlap, and none may reach past `committed_len`.

The journal is rewritten whole at every commit, and holds one record per entry, so the bytes written for it grow with the square of the number of files. That is the cost of the simple format; an entry log that is only appended to is not built.

#### One batch

1. **Choose the batch.** From the next file in the order the folder was walked, take files while their worst-case size in the archive (stored, or deflate's bound, with headers) fits in the space free right now, minus `--keep-free` and minus the room kept for the folder entries, the central directory and the journal. A batch holds at most 512 files and 2 GiB.
2. **Open each source** without following a link. On Windows the share mode lets others only read, so nothing can write to the file, rename it or delete it while it is open. Its identity must be what the walk recorded.
3. **Compress it into the archive** at the archive's end, as a pack that keeps its sources does.
4. **Check the source did not change**: the open file and the name must both still have the identity recorded at step 2. A file that changed, or that could not be read, is dropped: the archive is wound back to where its entry began, the file is left alone, and the run reports it at the end.
5. **Flush the archive**: `fsync` on Linux, `F_FULLFSYNC` on macOS, `FlushFileBuffers` on Windows.
6. **Compare.** For every entry of the batch, the local header is read back from the archive and must say what was written; the data is decoded and its length and CRC-32 checked; and the decoded bytes are compared one by one with the source, opened and read again. If the archive does not read back, the batch is dropped and nothing of it is removed. If the source differs, its entry stays and the source is kept and listed.
7. **Commit.** The journal is saved with the batch's entries and the new `committed_len`.
8. **Remove the sources**, each only if the name still has the identity the comparison saw, and every folder from the source folder down to it is a folder and not a link. Files are unlinked, not moved to the trash, which would free nothing. Then the folders are flushed: one `syncfs` on Linux, each folder elsewhere.

When every file is packed:

9. The folder entries, the central directory and the end records are written after `committed_len` from the journal, flushed, and read back: the zip crate must list every entry under its name, and `archive::read_back_zip` must give every entry the path and kind it was packed from. Then the journal records `done`.
10. The archive is renamed to its name with `platform::rename_no_replace`, and its folder flushed.
11. The folders the run emptied are removed, from the deepest up, then the folder that was packed, each only if it is empty. A folder that holds anything stays.
12. The journal is deleted, then the record.

Symbolic links are packed in the batches like files, their target text compared with the entry before the link is removed. On Windows, extraction writes a link back as a small text file, so a pack that removes sources refuses a folder that holds one.

#### What the comparison proves

- That the writer, the offsets and the decoder agree, and that the bytes the system holds for the archive decode to exactly the bytes the source holds now. It is a comparison of contents, not of checksums, so it does not rest on CRC-32.
- Not that the drive holds them. A read right after a flush may be answered from memory. There is no `--verify-from-disk`: a read that goes around the cache is `O_DIRECT` on Linux, which some file systems refuse, `F_NOCACHE` on macOS, which still serves pages already in memory, and `FILE_FLAG_NO_BUFFERING` on Windows through a second handle, which the run's own lock refuses. No test could show on all three that such a read came from the drive, so it is left out rather than claimed.
- The cost: every file is read twice, once to compress it and once to compare it, and the archive is read once.

#### Resume

Running the same command again resumes.

1. The journal is loaded and checked, and the profile record must name its archive and folder. Then the folder is walked and checked again as for a new run, except that what is left of committed entries is not checked: it is compared instead.
2. The archive is cut back to `committed_len`. It must not be shorter.
3. For every committed entry whose source is still in the folder, the entry is read back and **compared byte for byte with the source**, whatever the journal says about it. Equal: the source is removed, unless it has another hard link. Different: it is kept and listed. So the worst a wrong journal can do is have a file removed that the archive holds byte for byte. An entry that does not read back from the archive stops the run before anything more is removed.
4. The files still to pack go on in batches.

| Interrupted during | State on disk | What a resume does |
|---|---|---|
| Choosing, opening, compressing | Bytes past `committed_len`; sources untouched | Cuts the archive back, packs the batch again |
| Flushing, comparing | Same | Same |
| Committing | The atomic rename happened or not | The row above or the row below |
| Removing sources | Some committed files removed, some still in the folder | Compares each one still there with the archive, removes it if equal, goes on |
| Writing the index | `done` not set; bytes past `committed_len` | Cuts them off, writes the index again |
| Renaming, removing folders | `done` set | Renames if that is still to do, removes the folders that are empty, finishes. The folder that was packed may already be gone, and the run is then found by its journal alone |
| The disk filling in a batch | A write fails | The batch is dropped, the archive cut back, the run stops with status 3 and says how much to free |

`Ctrl+C` drops the batch being packed in the same way, and the run exits with status 130.

Cutting the archive back does not always give the space back at once. Measured on macOS 27.0 with a 700 MB APFS disk image: after a write failed because the volume was full, `ftruncate` shortened the file to 0 bytes and left its 440,320 blocks (225.4 MB) allocated, with 15.4 MB reported free, and a second truncation to the same length changed nothing. With 2 MiB freed elsewhere, extending the file to the size of its allocation and truncating it again released the blocks. So wherever the archive is cut (`remove::cut`), a file that still holds more than 1 MiB past its length is extended over those blocks and cut again; nothing past `committed_len` is ever read. The plan counts that space as free, and a run that finds the drive still too full says how much is held and that a few megabytes have to be freed.

#### Restore

`hatchzip pack --restore <archive>` stops a pack for good and puts the files back:

1. The journal records `restoring`. From here the pack command refuses to go on, so a restore that was begun is never undone by packing more.
2. The archive is cut back to `committed_len`, and every committed source still in the folder is compared and removed as in a resume: it is about to come back from the archive.
3. The archive is finished as it is, exactly as step 9 does, and given its name. It is now an ordinary ZIP of what was packed.
4. It is extracted in place into the folder it was packed from by the ordinary engine (`session::open`, `session::begin`, `engine::Run`), with its journal, its record and its resume. A file that is still in the folder at the path of an entry was kept by the pack. If it held the entry's bytes, as a file with a second hard link does, it stays as it is and the archive's copy is dropped ("Skip" in [Replacing existing files](#replacing-existing-files)). If it had changed, both stay: the folder's own under its name, the archive's copy next to it as `name (2).ext` ("Keep both"). Nothing of the person's is replaced.
5. Every folder gets the mode and time the journal recorded, then the pack's journal and record are deleted.

If the archive and its extraction journal are both gone when a restore is run again, the extraction either completed or the archive was moved away. The two are told apart by looking for every packed file in the folder: if any is missing, the restore stops and asks for the archive.

Its space need is that of extracting the archive in place.

#### Refused before anything is touched

Besides what every pack refuses:

- An archive on another drive than the folder: the archive has to grow where the files leave.
- A folder on a network file system or a FUSE mount, where a flush may not mean what it says. On Windows a network share is recognised; a user-space file system is not.
- A folder inside iCloud Drive or `~/Library/CloudStorage` on macOS, or inside a OneDrive folder on Windows, where removing a file can remove it from the cloud. Other sync clients are not recognised; see below.
- A file with another hard link: removing one name frees nothing, and the names would come back as separate files. `--keep-hard-links` packs it and keeps it.
- Anything with metadata a ZIP made here does not hold: extended attributes (on macOS these include resource forks, Finder tags and the quarantine mark; on Linux, access control lists and capabilities), a macOS access control list, the macOS flags for hidden, locked and append-only, and on Windows alternate data streams, permissions of the file's own rather than inherited ones, and the read-only, hidden, system and encrypted attributes. `--drop-metadata` packs them without. Three macOS attributes are not counted, since the system attaches them for its own bookkeeping and every file an app touched has one: `com.apple.provenance`, `com.apple.macl` and `com.apple.lastuseddate#PS`. Nor is the SELinux label on Linux.
- A file of 1 MiB or more whose space on disk is less than its size by a quarter and by more than 1 MiB: a sparse file, or one the file system compresses, extracts back in full, so the way back may not fit. `--allow-sparse` packs it.
- Names in one folder that differ only in case, unless the folder is known to keep them apart: extraction would refuse them here, and the pack could not be undone.
- A path longer than extraction can write on this system.
- A symbolic link, on Windows.
- An archive that could pass 4 GiB on FAT.
- Too little free space for the largest file's worst case, the index, the journal and `--keep-free`.
- A journal without the profile record, a folder already being packed into another archive, an archive or an unfinished file already at the names the run would use, and a pack whose restore has begun.

#### Space

At any moment the disk holds the files not yet removed and the archive so far, and a batch adds its compressed size before it frees its sources. The least that can work is a batch of one file: the largest file's worst-case size in the archive, plus the folder entries and central directory (about 110 bytes and the name for each entry at the most), plus twice the journal, plus `--keep-free`. `pack --remove-sources --check` reports that number and writes nothing. The worst case is used rather than a guess at the ratio, since media does not compress and a check that promised and then failed would be worse than one that asks for more. A batch is sized against the space free at that moment, so a run with more room takes larger batches.

Snapshots (APFS local snapshots, Time Machine, Volume Shadow Copy, btrfs, ZFS) keep removed files, so the free space may not grow. The run is safe then: it stops when the next file does not fit and says so.

#### What is not guaranteed

- **A change another program makes to a file while it is packed, on Linux and macOS.** Nothing keeps a program from writing there. A change that alters the file's size, modified time or change time is noticed and the file kept. One that alters none of them, such as a write through a memory mapping whose time is not yet updated, is not noticed between the comparison and the removal.
- **A file another program has open.** On Windows it is left in the folder and listed. On Linux and macOS it is removed if it compares equal; its space stays in use until the program closes it, and what the program writes afterwards is lost.
- **That the drive kept what it was told to.** A flush is as good as the drive's promise. A drive that acknowledges a flush it did not do can lose data on power loss; killing the process cannot show this, and no power cut test is run.
- **Sync clients that are not recognised**, such as Dropbox or Google Drive in a folder of their own.
- **Metadata**: creation times and owners are never kept, and setuid, setgid and sticky bits are not set again, as for any extraction. `--check` counts the files of another owner and those with such bits.

#### Tests

`crates/cli/tests/pack_remove.rs` kills a run with `HATCHZIP_CRASH_AT` after the record, the creation of the archive and the journal's start, after every entry, after a batch is compressed, flushed, compared and committed, after every single removal, after the folders are flushed, after the index, after `done`, after the rename and after every folder is removed, at several counts each. After each kill it checks, against the contents taken before the run, that every file is in the folder unchanged or decodes from the archive below `committed_len` to exactly its bytes, and that nothing next to the folder changed. The same command then has to finish, the archive has to equal the one an uninterrupted run makes entry for entry (name, kind, method, sizes, CRC-32, mode, offset, and a file's time), `unzip -t` has to pass where Info-ZIP is installed, and extracting it in place has to give back the tree with every file's SHA-256, mode and time, every link and every empty folder. It kills one run again and again until it finishes; restores after kills at ten of those points, and kills the restore at each of its own steps and at both commit points of its extraction; changes a source (grown, shrunk, replaced by another file, deleted) with the debug knob `HATCHZIP_PACK_TOUCH` before it is opened, while it is read, before it is compared, after it is compared and after the commit, and checks that what the file holds afterwards is never removed; edits the journal to claim a wrong CRC, another entry's name, a wrong offset and a path outside the folder, and cuts the archive short, with nothing removed; plants a journal without a record; and checks each refusal changes nothing. A file over 4 GiB is an ignored test run by hand.

## Checking a listing

`hatchzip_core::listing` runs the checks above that depend only on the entries, for a caller that has read an archive's index itself and has not got the archive on disk, such as a tool that fetches a ZIP central directory over the network. Nothing in it opens, creates or writes a file.

- `Listing::new(len, tail_start, units)` takes each unit's offset and its entries' stored names, sizes and kinds. The units go through the same checks as `Job::open`, with the same messages: names outside the output folder, names this system can't create, entries listed twice, files or links where a folder is needed, hard links to anything but a file, sparse files, devices and other entries that can't be created, `.hatchzip-part`, `.hatchzip-pack-part` and progress file names, data past the end, two units at one offset, sizes no disk holds and more than 1 GB after the last unit. A hard link counts at its target's size, as in a tar, and a symlink's size is the length of its target.
- Names go through `safe_path`, as for tar and 7z, whatever the format. That is stricter than the ZIP and tar parsers in a few cases: a ZIP name such as `a/../b` or `C:/x`, which the ZIP parser resolves to `b` and `x`, is refused, and so is a tar folder entry such as `../x/`, which the tar parser skips. A listing never accepts a name that opening the archive refuses.
- `Listing::check_destination(out)` adds what depends on the output folder: names that differ only in case, path lengths, links on the way, and a destination that can't become a folder. A relative `out` is resolved first, as an extraction resolves it. Files already at the entries' paths are not looked at. `Listing::check_default_destination(out)` also refuses a link at `out`, for a folder the caller worked out rather than one the person named, as HatchZip refuses one at the folder it names after the archive.
- `Listing::plan(out, archive_dir, keep_free, keep_archive)` returns a `SpacePlan` from the same replay as [the space check](#the-space-check). A listing has no data offsets, so a large entry that could stream is counted whole: the plan never asks for less than `hatchzip check`, and can ask for more for one large stored or deflated entry on a filesystem that punches holes. The archive is assumed to be in `archive_dir` already.

What only the archive's bytes show (overlapping ZIP entries, damage, a wrong password, each format's own refusals) is still checked when the archive is opened.

## Operating systems

Everything that differs between systems lives in `crates/core/src/platform/`, one file per system:

| | Linux | macOS | Windows |
|---|---|---|---|
| Flushing a batch | One `syncfs` | `F_FULLFSYNC` per file | `FlushFileBuffers` per file |
| Directory flush | `fsync` on the directory | `fsync` on the directory | Not possible; NTFS journals renames |
| Same disk check | Device ID | Device ID | Volume prefix of the canonical path |
| Unix permissions | Restored for files and folders, without setuid, setgid and sticky | Same | Ignored |
| Symlinks | Created | Created | Written as a small text file holding the target, as Git does without developer mode |
| Hard links | Created, or copied where the filesystem has none (FAT32, exFAT) | Same | Same |
