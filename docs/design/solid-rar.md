# Solid RAR in place

Status: approved. Steps 1 and 2 of section 10 are in the tree: the decoder (`vendor/unrar-ng-sys`, `crates/core/src/archive/rar/snapshot.rs`) and the engine (`crates/core/src/archive/rar/solid.rs`, `crates/core/src/archive/rar_volumes.rs`, `Run::stream_solid`). Step 3, the front ends and the rest of the documentation, is a plan. Section 9 says what was tested, and section 11 where the engine differs from this text.

In a solid RAR every file is compressed together with the files before it, so it decodes only front to back. HatchZip refuses it in place because UnRAR could not save its decoder. The patched UnRAR saves it between two files and restores it into a fresh one, so a solid RAR can be freed from the front like a compressed tar ("Inside one xz block or zstd frame" in [how it works](../how-it-works.md)). This document follows that design and says where RAR differs.

**Scope: the RAR 5 archive format with the RAR 5 compression algorithm.** The RAR 7 algorithm, solid RAR 4 and older stay refused in place (section 8).

## 1. What crosses from one file to the next

### RAR 5

| State | Carried | In the snapshot |
|---|---|---|
| Window, its size, the position in it, whether it was filled | Yes | Yes. Until the window is full, only the bytes before the position |
| Four last distances, last match length | Yes | Yes |
| Huffman tables: literals, distances, low distances, repeated distances | Yes: a file's first block may reuse them | As the code lengths they are built from |
| Huffman tables each decoding thread's slot last held | In memory, yes. Used only by a block after a file's first that has no tables of its own | No, see below |
| Whether a table was read | Yes | Yes |
| Position at which output is next written | Yes | No: follows from the position once everything is written out |
| Bit length table | No: rebuilt with every table | |
| Pending filters, buffered input, block header, output count | No: reset by `UnpInitData` for each file | |
| Checksum state, cipher key and IV | No: set for each file from its own header | |
| PPMd, RarVM | Not used by this algorithm | |

A file stored without compression, a folder or a link does not touch the decoder, whatever its solid flag says: UnRAR resets the decoder only when it decompresses a file whose solid flag is off. So a boundary needs no snapshot only when the next file that is really decompressed is not solid, or when none is left. Stored files, folders and links in between don't count. After a stored file with the flag off, the next solid file still needs the old window.

**The thread slots.** With several threads UnRAR decodes a file's blocks side by side, and each slot keeps the tables of the last block it had, across files. Only the first slot gets the decoder's own tables when a file starts. A later block with no tables would be decoded with whatever its slot held, so a restored decoder could give other output than one that went on. RAR does not write such blocks as far as is known: 1,706 blocks in 343 files of the unencrypted test sets hold none, while 109 of the files start with a block without tables, which uses the decoder's own. An archive that did would depend on the number of threads in UnRAR itself, and its checksums would most likely fail in the check pass, before anything is touched. The fuzz target passes over such data.

The snapshot is 499 bytes plus the window. The code lengths are worked out from the finished tables, so the decoding path is unchanged.

The RAR 7 algorithm carries the same state with a larger distance alphabet (80 codes, not 64). The format has no room for it, and saving refuses a decoder that last ran as RAR 7's.

### RAR 4

Everything above in its RAR 3 form (window up to 4 MiB), and also the code lengths the next table is coded against, the low distance repeat state, the filter programs and block lengths later files refer to by number, and the whole PPMd model: a heap of linked contexts, 8 MiB in the test sets and up to 256 MiB nominal.

## 2. What is freed when

Points lie only between two files. At a point, everything before the next file's header is freed: earlier files' data and their headers.

- **Holes, in a single file and in a set.** The archive is punched from the front, volume by volume, and every volume keeps its name and length until the end, as with a split compressed tar. A volume whose files are all out is one hole.
- **Each volume keeps its own first headers** (signature, encryption header, main header), usually one file system block. UnRAR cannot open a volume without them. This is the one difference from a compressed tar, and the space plan counts it per volume.
- **File headers are punched too.** Keeping them would leave most of an archive of small files allocated: a file packed to less than 4 KiB fills no whole block, so its data alone would free nothing.
- **A step** is the larger of 256 MiB of output and the window's size, so snapshots never add more writing than the output itself. The point is the first file boundary after the step.
- **Nothing is freed inside a file.** A solid archive holding one 40 GB file needs room for that file, as a compressed file in a RAR that is not solid does today. A point inside a file would also need the bit position, block header, pending filters, checksum and cipher state, and is left out.
- **Where holes cannot be punched** (FAT, exFAT), nothing is freed until the end, as for compressed tars, and no snapshot is written.

## 3. Finding the set again

The first volume never goes away, so the set is found by its name exactly as today. Volumes are deleted only at the commit, from the last to the first, with every entry already out.

On resume the journal's point names an archive byte, and so a volume and an offset in it:

1. Volumes before it: signature and main header only.
2. Its volume: main header, then the file headers from the offset on.
3. Volumes after it: read whole, as today.

UnRAR is opened at the point's volume and sent to the offset with a new call, `RARSeekHeader`. It is needed because opening a volume makes UnRAR read on to its first file header, which may be in a hole. The call discards whatever UnRAR found there, an error included. Its success says nothing about the offset: a wrong one can succeed too, and UnRAR then reads on from there. So the next file is always reached through `Session::seek`, which compares the name and the header with the ones HatchZip parsed.

**Everything before the point is gone, whatever it reads as.** A hole reads as zeros, but after a power cut a range that was punched or cut may hold its old bytes again, or some of them. So nothing before the point is ever parsed, not even when it looks intact:

- in the point's volume, HatchZip goes from the kept headers straight to the offset, and does not follow the main header's locator to a quick open record or a recovery record that lies before it;
- in the volumes before it, only the kept headers are read. Their file headers, recovery record, quick open record and end-of-archive header are all in the freed range. That more volumes follow is known from the journal's list, not from an end header;
- the punched range is recorded by the point, not worked out from what the volume holds, so a range that came back is never decoded. It is punched again once section 6 has shown that it is still the run's.

## 4. The check before anything is touched

An in-place run first decodes the whole set once, writing nothing (`SolidStream::verified` answers no, as for a solid 7z). UnRAR compares every file with its CRC-32 or BLAKE2 hash, and HatchZip compares its length. A file with neither checksum makes the set refused in place, as a tar with `--check=none` is.

The pass also records, for each compressed file, the SHA-256 of its first 1 MiB of output (all of a smaller one). Section 5 uses it.

The extracting pass checks every checksum again, and a point covers only files that passed in that pass. An archive that changes between the two passes therefore stops the run before the changed part is freed.

## 5. A point, step by step

1. **Snapshot.** Save the decoder to the snapshot file the journal does not name (`<archive>.hatchzip-state-0` or `-1`), through a temporary name, flushed, with its SHA-256 computed on the way. The window is written in 1 MiB pieces, with no copy of it in memory.
2. **Check it.** Read the file back into a second decoder. The snapshot file must end exactly where the decoder stops reading. Its length and SHA-256 must match, saving the second decoder again must give the same SHA-256, and it must decode the next compressed file's first 1 MiB to the SHA-256 recorded in section 4. Then it is closed.
3. **Files.** Flush the output files and folders, and read the files back.
4. **Journal.** Record the point: the archive byte, the snapshot file with its length and SHA-256, the window size, the length and SHA-256 of the output checked in step 2, the SHA-256 of each piece about to be punched and a digest of the consumed bytes outside those pieces (section 6).
5. **Punch** up to the point, piece by piece.
6. **Delete** the other snapshot file.

If step 2 fails, extraction stops without freeing any more bytes. The previous point and its snapshot remain available for a retry. Memory for the second decoder is settled before the run starts (section 7), so this is left for damage and failed reads.

A point skips steps 1 and 2, whatever the dictionary, only when the next file that is really decompressed is not solid, or none is left. The file right after the point does not decide this: if it is stored and its solid flag is off, the solid file after it still needs the decoder from before the point, and the bytes that led to it are punched (section 1).

| Crash during | What is left | On resume |
|---|---|---|
| Files being written | Previous point and its snapshot; files after it unclaimed | Those files are decoded again. What is at their names is removed only if it is known to be the run's own, see below |
| 1, 2 | The same, and a snapshot file the journal does not name | The same; the unnamed file is overwritten or deleted |
| 3 | The same | The same |
| 4 | The old journal or the new one, never a mix; both snapshots exist | Whichever is in force has its own snapshot and its archive bytes |
| 5 | New point; part of the range punched | Goes on from the new point; the rest is punched with the next one |
| 6 | New point, both snapshots | The unnamed one is deleted |
| Commit | Everything is out | Volumes, snapshots and journal are deleted, as today |

**Files that are not the run's.** Someone may write a file at one of those names after the run stopped, or while it runs. So a resume removes nothing it cannot tell for its own, and a finished file gets its name only where nothing has it, never by replacing what appeared there. A resumed solid RAR uses its saved decoder to compare these files with the archive before removing them.

**One handle at a time.** `archive/rar.rs` allows one open UnRAR handle, since UnRAR keeps state in globals. Step 2 opens a second while the first waits between two files. They never run at the same time, so both belong to one turn. On Android, UnRAR's descriptor is a copy that shares its file position with the original, so the second handle would move the first one's position. The position has to be saved before step 2 and put back after it, and this needs its own test.

## 6. Resume, restore and the journal version

**Resume.** The snapshot must exist, with the recorded length and SHA-256, and load. The check pass of section 4 then runs from the restored decoder to the end of the set before anything is touched, starting with the recorded 1 MiB. A missing or changed snapshot refuses the run with nothing changed. As with a compressed tar, that extraction then cannot be completed unless the file is put back; the files before the point are complete.

**Is it still the same archive?** A set made again under the same names has the same main headers, so the kept headers prove nothing about the volumes after the point. The journal records for each volume, when the run starts:

- its length and its file ID, as version 13 does for volumes picked by hand;
- the SHA-256 of its kept headers;
- the SHA-256 of all its other headers, as HatchZip parsed them. Each file header holds the sizes, the times and the checksum of its data, and in a split file the checksum of that volume's piece, so another set, or the same files packed again, gives another hash. For the point's volume the journal's point holds the hash of the headers from the point on, in place of this one.

The first and last blocks of a volume, which the kept archive's check uses, are not enough here: the first is partly freed, and two sets can share both ends.

The initial journal also records the SHA-256 of each complete volume. Computing these digests costs one full read of the archive before extraction starts. Before the first point, both resume and restore compare the length, header records and complete digest. A later volume copied back byte for byte can have a new file ID. The run uses that ID on its next save. The first volume keeps its identity, as do all volumes in older initial journals without complete digests. A mismatch stops the run before any output is removed. At the first point the checkpoint replaces these initial records.

| Volume | What resume checks after a point |
|---|---|
| After the point | Length, kept headers and all remaining headers |
| At the point | Length, kept headers, the consumed prefix as described below and the headers from the point on |
| Before the point | The consumed prefix of each volume still at its original length. A missing or shortened volume is left alone |

**Interrupted punches.** A set overwritten in place can keep its file IDs, lengths and first headers. Each point therefore records a SHA-256 digest for each piece to be freed, up to 16 MiB per piece. A separate digest covers the consumed bytes outside those pieces, including alignment gaps. It covers the whole consumed prefix if the volume is too small to punch. A missing or mismatched digest for these bytes stops the run.

A power loss can leave some blocks of a piece punched and others still allocated. Before punching, the journal also records a SHA-256 for each 4 KiB chunk of the piece. This is the smallest punch alignment HatchZip uses and divides the larger alignments. The space plan counts 64 hexadecimal bytes per chunk for the largest packed range between consecutive points, including the alignment overlap. It follows the file boundaries because one large file can exceed the output step.

Only the latest point keeps chunk digests. Before saving the next point, a resumed run retries any outstanding original pieces while the old journal still covers them. HatchZip flushes the affected volumes and reads the pieces back. Each must be all zeros or match its original digest. Otherwise the old journal stays in force. Earlier pieces keep their offsets and whole digests through cleanup. The final commit also flushes and checks the last punches before dropping their chunk digests.

A piece that reads as zeros or matches its original digest passes. For a mixed piece, every chunk must read as zeros or match its own digest. A changed byte in any other chunk stops the run, as does a mixed piece from an older journal without chunk digests. HatchZip requires a matching length, kept headers and alignment gaps, and a matching device and file ID where stable. Elsewhere (FAT, exFAT, Android's shared storage) none is recorded, and the chunk digests decide, as the piece digests do for whole pieces. It records the verified mixed bytes' digest in memory. The output for the entire piece was flushed, checked and journaled before punching began.

The decoder checks the remaining data before extraction continues. Only a writable extraction finishes the interrupted punch. It rechecks the file identity, kept headers and mixed digest through the handle used to free the piece. A second interruption can retry from the same journal. The final deletion check still requires zeros or the original digest for every piece.

After a checkpoint, a volume with recorded pieces must still have the same device and file ID where stable, even if every piece reads as zeros. An unpunched volume needed for decoding can still be copied back if its headers and recorded consumed bytes match and the remaining data passes the decoder check.

**A hostile snapshot.** The journal's SHA-256 catches damage, but someone who can write the snapshot can write the journal, so the loader trusts nothing. The caller gives the length and the largest window allowed. The position, the saved length, the four distances, the match length and every code length are checked before the window is allocated or filled. The match length matters most, since UnRAR copies that many bytes without a check of its own. UnRAR checks on use that a distance stays inside the window, but it accepts 0, which would copy to the output what the window's memory held before. No archive can give that distance, and the loader refuses it.

**Restore.** Before the first point `restore` works as it does for any archive that has not been cut. With a point in force it is refused, as for a compressed tar: the files before the point cannot be put back.

**Journal version.** In-place solid RAR runs use version 25 from the initial save through cleanup, or 26 when the front end deletes the archive itself. Older builds refuse both as newer. Initial journals written before volume records were added can still be read, but cannot establish the original set before the first point.

**Builds without the patch.** `cargo install` ignores `[patch.crates-io]`. The vendored crate announces itself through `links` metadata, as the xz and zstd ones do, and `crates/core/build.rs` sets `cfg(rar_snapshot)`. Without it a solid RAR is refused in place as today.

## 7. Space and the largest dictionary

File sizes are in the headers, so the plan is computed, not estimated. With *O(k)* the output on disk after file *k* and *P(k)* the archive bytes before the next header, the extra space needed is at most the sum of:

- the largest *O(k)* - *P(k)* at any point;
- the most output between two points: a step plus the largest file that can end it;
- two snapshots, each 499 bytes plus the smaller of the window and the solid data before the last point;
- for each volume, its kept headers and the partial blocks at the ends of its hole.

### Measurements

Apple M6, macOS 27.0, internal SSD, `clang++ -O2`, three runs each. Other sessions were using the machine (load average 23 at the end), so the times are on the high side. The sets are `rar -m1 -s` archives of 1.5 dictionaries of data, with the window full at the snapshot. Reads are from the disk: `mincore` showed none of the file in memory.

| Dictionary | Save, write and flush | Read and load |
|---|---|---|
| 32 MiB | 0.019 to 0.025 s | 0.006 to 0.009 s |
| 64 MiB | 0.036 to 0.053 s | 0.012 to 0.020 s |
| 128 MiB | 0.077 to 0.135 s | 0.027 to 0.035 s |
| 256 MiB | 0.145 to 0.235 s | 0.060 to 0.088 s |
| 512 MiB | 0.232 to 0.504 s | 0.102 to 0.157 s |
| 1 GiB | 0.626 to 1.071 s | 0.281 to 0.368 s |

The prototype that was timed wrote 17 bytes more in front of the window than the format does now.

These times leave out SHA-256. Hashing in pieces of 1 MiB with the `sha2` crate the lockfile has (0.11.3), in a release build on the same machine under load, three runs each:

| Bytes | One SHA-256 pass |
|---|---|
| 256 MiB | 0.083 to 0.095 s |
| 1 GiB | 0.340 to 0.414 s |

A point needs three passes: over the snapshot as it is written, as it is read back, and over the state the second decoder saves again. That is about 0.3 s at 256 MiB and 1.2 s at 1 GiB, on top of the times above, for every 256 MiB or 1 GiB of output. This processor has SHA-256 instructions. One without them takes longer, and was not measured. The pieces about to be punched (section 6) are read and hashed once more too: about 0.1 s of SHA-256 for 256 MiB of archive, plus the read.

### The largest dictionary

- **1 GiB on 64-bit desktops.**
- **32 MiB on Android and in 32-bit builds**, where two windows come to the same 64 MiB the tar check already peaks at.
- **Two windows may take at most half of the physical memory.** A point holds two for a moment, 2 GiB at the cap. macOS and Linux overcommit, so allocating the second one may succeed and the process be killed when it fills. The memory is read before anything is touched, and a set that would need more than half of it is refused in place there and then. A plan that counts on points must not find out halfway that it cannot take them. In a Linux container the cgroup's limit counts where it is lower, and where the memory cannot be read the limit is 32 MiB.

**Resuming with less memory.** The set may have moved to a smaller computer or into a smaller container since the point was taken. The memory is read again on resume, before anything is touched, and compared with the window size the journal records:

- Two windows fit in half of it: the run goes on as before.
- They do not: the run can restore its point, which takes one window as extracting with `--keep-archive` does, but cannot take another. It goes on only if the free space holds the rest of the output with nothing more freed. Otherwise it is refused with nothing changed, and the message says how much memory or how much free space it needs. The same run can be resumed once either is there.
- The one window cannot be allocated: refused in the same way.

The limits of 1 GiB and 32 MiB hold on resume too. A point taken on a desktop with a larger dictionary than Android's limit is refused there with nothing changed.

Larger dictionaries are refused in place, with a message that names the dictionary's size, and still extract with `--keep-archive` up to today's 4 GiB.

## 8. What stays refused in place

All of these can still be extracted with `--keep-archive`, where they can today.

- **Solid RAR 4 and older.** Without PPMd the state would be small. With it, the model has to be saved, and it is a graph of raw pointers: loading one from a hostile file means checking every node and link. The model cannot be left out either. In two sets with text compression forced, dropping it broke the files that followed at 20 of 23 boundaries. RAR 6.23 did not choose PPMd in the three sets that left the choice to it, but their text is generated and says little about real text. A version without PPMd is possible later: the check pass would show whether a set uses it before anything is touched.
- **The RAR 7 algorithm.** RAR 7.00 wrote it only for the 4,480 and 4,736 MiB dictionaries, above the 4 GiB HatchZip accepts at all, and refused 200 KiB and 1,300 KiB ones. No test covers a window of it that wrapped, so the decoder cannot be saved after such a file, and a solid set that holds one is refused before anything is touched.
- A dictionary over the limit, or two windows over half of the memory.
- A file with no checksum.
- A file that declares a larger window than the first one of its solid group. RAR does not write these; a straight decode may accept one that a restored decoder refuses.
- What is refused or kept today: `--only`, `--skip-damaged`, volumes picked by hand, a hard-linked archive. Solid RAR 5 archives with hard links or file copies require `--keep-archive` because a resume point can free the target header.

## 9. Evidence

**In the test suite** (`crates/core/src/archive/rar/snapshot.rs`): four sets of 22 to 27 KB made by RAR 7.00 with a 256 KiB dictionary that 700 KB of files fill almost three times, as one file, as volumes, with `-p` and with `-hp`, and the older `rar5-solid` set. For every file of every set, everything before the file's header is gone except each volume's first headers. The snapshot is loaded into a fresh decoder and every remaining file must match the straight decode byte for byte, as must the decoder's state in front of each. This runs three times, with the freed range read as zeros, as its old bytes and as other bytes. Without the snapshot at least 14 files of the set in volumes cannot be decoded. A sixth set, `rar5-solid-repeats` (6 KB), goes through the same test. No set notices a wrong distance or match length, see below, so a separate test covers them: blocks of random bits, decoded with the tables of `rar5-solid-repeats` by the decoder that went on and by a restored one, must come out the same, and must not when any one of the four distances or the length is changed. Each check of the loader has a snapshot that breaks only it, and the `rar_restore` fuzz target loads damaged snapshots and decodes on.

**With the prototype**, whose driver is not in the repository. The sets were made by RAR 7.00 and RAR 6.23 on GitHub runners from about 2 MB of generated text, x86 code, audio-like and image-like data, random data, and empty, tiny and duplicate files.

| Sets | Result |
|---|---|
| 13 RAR 5 sets: dictionaries of 128 KiB to 1 MiB, methods 1, 3 and 5, one file and 4 or 5 volumes, `-p`, `-hp`, solid groups (`-s3`, `-se`, `-sv`), stored files, recovery records, BLAKE2 | All 27 boundaries of each restored, with 1 and 8 threads, and with the snapshot saved by one and loaded by the other: 52 runs |
| The same without the snapshot | 11 to 24 of the 27 boundaries fail, so the comparison does notice a missing state |
| A RAR 5 set decoded in windows that are not a power of two (300,000, 393,216 and 700,001 bytes) | All boundaries, 1 and 8 threads |
| 10,000 damaged snapshots, with 1 and 8 threads, under AddressSanitizer and UndefinedBehaviorSanitizer. About a third loaded and went on to decode, many of them random blocks with the loaded tables | No finding. With the match length check removed the run hung copying one match, and with the position check removed it crashed, so it does test them |

**The distances and the match length.** RAR does not seem to use those of the file before. Each was changed in the decoder in front of every solid file of the six fixture sets and of the 13 RAR 5 sets, 370 files, and every file still decoded to its checksum. `rar5-solid-repeats` was made to provoke it: its files start in the middle of a run of matches with one distance, or with four that take turns. UnRAR keeps them, so an archive may use them, and the snapshot holds them for that.

The filters seen were delta, E8 and E8E9; none of the sets has an ARM filter. UnRAR's own unaligned loads were left out of the sanitizer run.

**The engine** (`crates/cli/tests/rar/solid.rs`): every set above, and larger ones the test builds from their compressed files with stored files in between, is extracted in place with a point every 40,000 bytes. Runs are killed at every step of section 5, of the check pass and of the cleanup, and after every single point in a row, then resumed and compared. Other tests put another set's volume in each of the three places of section 6, before the point also written over in place; delete or cut a volume before the point; copy back one after it; remove, cut and change the snapshot; have it read back wrong; damage the set before the run and between its two passes; and resume with too little memory for two windows and without the password.

**Not tested:** Android; a 32-bit build; dictionaries over 32 MiB in the engine; real archives from the wild.

## 10. Steps

1. **Decoder.** The vendored patch with its `links` metadata, a safe Rust wrapper, small fixtures, the boundary tests in `crates/core`, and a fuzz target for the loader. No change in behavior.
2. **Engine.** The solid RAR walker, the check pass, points, journal versions 25 and 26, resume with the volume check of section 6, `restore`, the space plan, the memory check and the refusals. Tests kill a run at every step of section 5, in one file and in a volume set, plain and encrypted, then resume and compare. They also put a file of someone else's at an unfinished name, and another set's volume in each of the three places of section 6, before the point also by overwriting the volume in place. One set has a stored file that is not solid right after a point and a solid file after that, and one run is resumed with less memory than two windows need.
3. **Front ends and documentation.** Messages, the app's refusal text, Android's shared descriptors, how it works, formats, README and site.

## 11. Where the engine differs

- **A set that fits whole next to its archive is not freed as it goes.** It is extracted in one pass and deleted at the end, as a 7z solid block that fits is. A crash before that starts over from the archive, which is all there. The check pass, the points and the snapshots are for sets that do not fit, from 512 MiB of output on.
- **The check pass of a resumed run is part of opening the archive**, as it is for a compressed tar, so nothing the last run wrote is removed before it passed.
- **A volume before the point may also be gone, or have another length.** Nothing in it is needed, so the run goes on.
- **Pieces are aligned to the file system's freeing unit** (4 KiB or its block on Linux, 64 KiB on macOS and Windows), counted from the volume's start. What is left at either end of a volume's hole stays until the volume is deleted.
- **The second decoder starts at the next file that is decompressed**, not at the point, so a large stored file behind the point is not read twice.
- **The last commit records every volume at version 25**, including a single file and a run that took no points. Before deleting a volume, cleanup checks its length, device and file number where stable, first headers, and every piece freed. A final SHA-256 covers all bytes outside those pieces, including alignment gaps and the last file. Before extending a checkpoint digest, the run checks the bytes it already covers outside the freed pieces. A live run stops on a checksum mismatch and leaves the file in place. Cleanup after a restart leaves a replacement or a volume without that final digest in place and names it in the warning.
- **Archives an app hands over open are refused**, until step 3 does the shared descriptors.

## Decided

1. The limit is 1 GiB on 64-bit desktops, with the memory check of section 7.
2. The step is the larger of 256 MiB and the window. A fixed 256 MiB would free sooner and could write four times the output in snapshots.
3. FAT and exFAT are a follow-up. Shortening a finished volume to 0 bytes would free it there and keep its name, so the set would still be found, but it is a new kind of cut for the journal.
4. RAR 5 alone is enough for the first release.

## Known limitations

HatchZip assumes nothing else writes to the archive or its volumes during extraction. HatchZip detects changes made between runs and stops with exit code 4.
