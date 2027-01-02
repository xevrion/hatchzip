# Disk images (.dmg)

Research on whether HatchZip can read and extract `.dmg` disk images, and whether it can do so in place. Listing and extraction with `--keep-archive` are implemented. See [Packages and disc images](formats.md#packages-and-disc-images) for current support. The following research predates the implementation. Crate facts were read from crates.io and the crates' repositories on 2026-12-12. The image measurements were made on macOS 27.0 with `hdiutil`.

## Summary

- **Reading: yes.** Pure Rust crates read UDIF images in every compression `hdiutil` writes, and read HFS+ and APFS volumes, under licences compatible with MIT OR Apache-2.0.
- **In place: partly.** Space can be freed one UDIF chunk at a time (1 MiB of disk in every image measured), by hole punching, never by truncating the tail. Images made by `hdiutil create -srcfolder` lay files out contiguously, so most chunks become freeable as files come out. The chunks holding file-system metadata, and the chunk table itself, stay until the end.
- **Recommendation:** build it as keep-archive only first. Add in-place extraction later, only if people ask for it with large images.

## The format

A UDIF image (the usual `.dmg`) is a disk, not an archive. From front to back the file holds:

1. The data fork: the disk's sectors, cut into chunks, each stored raw, zero-filled or compressed on its own.
2. An XML property list. Its `resource-fork/blkx` array has one entry per partition (protective MBR, GPT header and table, the volume, the backup GPT). Each entry is a `mish` block table: a list of chunks, each with a type, a first sector, a sector count, a compressed offset and a compressed length.
3. A 512-byte `koly` trailer that points at the property list.

Extracting files means decoding the chunks into a virtual disk, finding the HFS+ or APFS volume in it, and reading the file system. The archive's "entries" are file-system extents spread over chunks, not records of their own.

## Readers

All crates below are read-only for the parts that matter here. "Pure Rust" means no C code is built; licences are as declared on crates.io.

### UDIF containers

| Crate | Licence | Last release | Covers | Pure Rust |
|---|---|---|---|---|
| [`udif`](https://crates.io/crates/udif) ([repository](https://github.com/Dil4rd/dpp)) | MIT | 0.5.0, 2026-12-04; repository pushed 2026-12-10 | zlib, bzip2, LZFSE, LZMA (XZ) and raw chunks, CRC32 checks, and a writer. Decodes a whole partition into a `Vec` or a `Write`; no `Read + Seek` over the disk | Yes: `flate2`, `bzip2` 0.6, `lzfse_rust`, `lzma-rust2`, `plist` |
| [`dmg-core`](https://crates.io/crates/dmg-core) ([repository](https://github.com/SecurityRonin/dmg-forensic)) | Apache-2.0 | 0.1.5, 2026-08-06; repository pushed 2026-08-20 | ADC, zlib, bzip2, LZFSE and LZMA chunks, plus `.sparseimage` and `.sparsebundle`. `DmgReader` is a `Read + Seek` over the disk that decodes chunks on demand ([README](https://github.com/SecurityRonin/dmg-forensic#readme)) | Yes, by its README: `bzip2-rs`, `flate2`, `lzfse_rust`, `lzma-rs` |
| [`dsk-dmg`](https://crates.io/crates/dsk-dmg) ([repository](https://github.com/danifunker/rusty-backup)) | MIT | 0.2.2, 2026-12-02; repository pushed 2026-12-10 | Raw, zlib, bzip2, LZFSE, LZMA and ADC chunks, NDIF, `.sparseimage`, encrypted images behind a feature, as a seekable stream ([README](https://github.com/danifunker/rusty-backup/tree/main/crates/dsk-dmg)) | Yes by its dependencies (`bzip2`, `flate2`, `lzfse_rust`, `lzma-rs`); the `bzip2` version was not checked |
| [`atlas-dmg`](https://crates.io/crates/atlas-dmg) ([repository](https://github.com/05Narwhal/atlas-dmg)) | MIT OR Apache-2.0 | 26.0.2-a, 2026-11-25, its only release | Raw, zero, zlib, bzip2, LZFSE, LZMA and ADC chunks, `#![forbid(unsafe_code)]` ([README](https://github.com/05Narwhal/atlas-dmg#readme)) | Yes: `miniz_oxide`, `bzip2`, `lzfse_rust`, its own LZMA decoder |
| [`apple-dmg`](https://crates.io/crates/apple-dmg) ([repository](https://github.com/indygreg/apple-platform-rs)) | Apache-2.0 OR MIT | 0.5.0, 2024-11-03 | zlib chunks only: no `bzip2` or `lzfse` dependency, and [`udif`'s comparison](https://github.com/Dil4rd/dpp/tree/main/udif#why-udif) lists no LZFSE or bzip2 support. Not enough for current images | Yes |

LZFSE is the codec that matters most: `hdiutil` writes it for `ULFO` images. The only pure Rust decoder used by these crates is [`lzfse_rust`](https://crates.io/crates/lzfse_rust) (MIT OR Apache-2.0, 0.2.1, 2026-04-14); [`lzfse`](https://crates.io/crates/lzfse) (MIT) builds Apple's C reference code. HatchZip already builds `bzip2` 0.6.1 with `libbz2-rs-sys`, `flate2` and `lzma-rust2` (see `Cargo.lock`), so `udif` would add `lzfse_rust` and `plist`.

### HFS+ and APFS

| Crate | Licence | Last release | Covers | Pure Rust |
|---|---|---|---|---|
| [`hfsplus`](https://crates.io/crates/hfsplus) ([repository](https://github.com/Dil4rd/dpp)) | MIT | 0.5.1, 2026-12-07 | HFS+ and HFSX, read-only, decmpfs compressed files. `HfsVolume<R: Read + Seek>` with `read_file_to` and `open_file` ([lib.rs](https://github.com/Dil4rd/dpp/blob/main/hfsplus/src/lib.rs)) | Yes: `byteorder`, `cmpfs` (MIT), `thiserror` |
| [`apfs`](https://crates.io/crates/apfs) ([repository](https://github.com/Dil4rd/dpp)) | MIT | 0.5.0, 2026-12-04 | APFS, read-only, decmpfs compressed files. `ApfsVolume<R: Read + Seek>` with the same calls ([lib.rs](https://github.com/Dil4rd/dpp/blob/main/apfs/src/lib.rs)) | Yes: same dependencies as `hfsplus` |
| [`dpp`](https://crates.io/crates/dpp) ([repository](https://github.com/Dil4rd/dpp)) | MIT | 0.7.2, 2026-12-10 | Joins `udif`, `hfsplus` and `apfs`, picks the file system, and adds PKG payloads. By default it decodes the partition to a temporary file first ([README](https://github.com/Dil4rd/dpp#readme)) | Yes |
| [`hfsplus-core`](https://crates.io/crates/hfsplus-core) ([repository](https://github.com/SecurityRonin/hfsplus-forensic)) | Apache-2.0 | 0.2.0, 2026-11-12 | HFS+ and HFSX catalog, data forks, decmpfs, over a byte buffer | Yes by its direct dependencies, including `forensicnomicon` (Apache-2.0) and `lzvn-core` (Apache-2.0) |
| [`apfs-core`](https://crates.io/crates/apfs-core) ([repository](https://github.com/SecurityRonin/apfs-forensic)) | Apache-2.0 | 0.3.0, 2026-11-12 | APFS container and volumes, extents, snapshots, decmpfs, encrypted volumes, over any `Read + Seek` | Yes by its direct dependencies, including `forensicnomicon` and RustCrypto crates |
| [`fs-mac`](https://crates.io/crates/fs-mac) ([repository](https://github.com/danifunker/rusty-backup)) | MIT | 0.2.6, 2026-12-04 | MFS, HFS, HFS+ and HFSX, read and write | Rust code, but depends on `libc` |
| [`fs-apfs`](https://crates.io/crates/fs-apfs) ([repository](https://github.com/danifunker/rusty-backup)) | MIT | 0.3.1, 2026-12-02 | APFS, including FileVault volumes behind a feature | Yes |
| [`hadris-apfs`](https://crates.io/crates/hadris-apfs) ([repository](https://github.com/hxyulin/hadris)) | MIT | 3.0.0-rc.4, 2026-11-22 | APFS, read-only; its description calls it experimental | Yes |
| [`atlas-hfsplus`](https://crates.io/crates/atlas-hfsplus), [`atlas-apfs`](https://crates.io/crates/atlas-apfs) ([repositories](https://github.com/05Narwhal)) | MIT OR Apache-2.0 | 2026-11-27 and 2026-11-25, first releases | HFS+ with journal replay; APFS with snapshots and sealed volumes | Yes |

Every licence above (MIT, Apache-2.0, or both) can be shipped in a project licensed MIT OR Apache-2.0; HatchZip already ships Apache-2.0 crates such as `sevenz-rust2` and `lzma-rust2`. All of these crates were first published in 2026 except `apple-dmg` and `lzfse_rust`, and most have one maintainer. None was tested here against real images.

The `dpp` family (`udif`, `hfsplus`, `apfs`) is the most used (`hfsplus` has the most downloads of the file-system readers on crates.io, 40,040) and the most active, and it is MIT throughout. Its gap is that `udif` has no random access over the disk, which in-place extraction needs; `dmg-core` and `dsk-dmg` have it. Since both file-system crates take any `Read + Seek`, HatchZip can pair them with a small chunk reader of its own (the koly trailer, the property list and the `mish` tables, comparable to the xz container code in `crates/core/src/archive/xz.rs`) and use `udif` only as a reference.

## In place

### What was measured

Eight images were made from one folder (six 3,000,000-byte random files and four 4,000,000-byte text files), in each of `UDZO` (zlib), `ULFO` (LZFSE), `UDBZ` (bzip2) and `ULMO` (LZMA), with HFS+ and with APFS (`hdiutil create -fs <fs> -format <format> -srcfolder`). The chunk tables were parsed, and for the two `UDZO` images the disk was decoded and every 4 KiB block of every file located in it.

- **Chunk size.** In all eight images the volume's chunks cover at most 2048 sectors, 1 MiB of disk. Random data was stored raw in `UDZO` and compressed (slightly larger than 1 MiB) in the other formats.
- **The tail.** The property list and the koly trailer are the last 10,440 to 11,396 bytes of each image.
- **Order.** Inside the data fork, chunks are not stored in sector order. In the `UDZO` HFS+ image, chunk 0 (sectors 0 to 1463: the volume header and the start of the B-trees) is stored 18,074,576 bytes into a 19,209,587-byte file, among the last chunks. In the `UDZO` APFS image, chunk 0 (the container superblock) is the last chunk in the file.
- **Files.** Every file lay in one contiguous run of sectors (one APFS file in two runs). Each file covered 3 to 7 consecutive chunks; neighbouring files shared the chunk at their boundary, and no chunk held parts of more than two files.
- **Checksums.** Every partition's `mish` table carries a CRC32 of its decoded sectors, and the koly trailer a CRC32 over those checksums. The data fork checksum was empty.

### Can the tail be truncated?

No. Truncation frees the end of the file first, and the end holds the chunk table and, in the images measured, the chunks with the file system's own metadata. Without those nothing else can be read, and the chunks after them in the file belong to files in no useful order. Copying the table and the metadata into the journal would make truncation possible, but it would still free chunks in the order they were written, which is not the order of any file.

### Can chunks be freed by hole punching?

Yes, at chunk granularity. Each chunk decodes on its own, with no state from the chunk before it, so the rule is the same as for a ZIP entry: a chunk can be freed once every file with a block in it is durable and journaled. Hole punching frees chunks in any order, as HatchZip already does for compressed tar ([How it works](how-it-works.md#freeing-space-inside-a-large-file)). The plan would be:

1. Before anything is touched, decode the whole image once, read-only, and check every partition's CRC32. Afterwards the punched chunks are gone and the checksums can't be checked.
2. Read the file system's metadata and record, for each file, the chunks its extents touch. A `Read + Seek` wrapper that notes which chunks each read decodes gives this without extent calls from the file-system crate.
3. Mark the chunks the metadata was read from, the partition map chunks and the tail as kept until the end, so a resume can read the file system again without the journal holding it.
4. Extract files in sector order. After each batch is durable and journaled, punch every chunk whose files are all committed. The journal records the punched chunks, and the chunk reader refuses to decode them: zeros are not a valid zlib or LZFSE stream.
5. Delete the image when the last file is out.

Peak extra space is one batch plus the shared boundary chunks still waiting for their second file, about 1 MiB per file in progress. That holds for images made from a folder, as measured above. It does not hold for images whose volume was used before being compressed (a read-write image converted with `hdiutil convert`): files can be fragmented over the whole disk, and a chunk shared by many files is freed only when the last of them is out. In the worst case nothing is freed until the end, and the run is a keep-archive run that needs the full space. APFS clones, where two files share extents, and HFS+ hard links make the same chunk wait for several files. The space check would have to count only the chunks a sector-order run can actually free.

Not checked: images with more than one volume, encrypted images, images whose chunks overlap or leave gaps, and the chunk sizes of images made by tools other than `hdiutil`.

## Recommendation

Build `.dmg` reading as **keep-archive only** first: list and extract HFS+ and APFS images, as solid RAR is today, with the image left in place. It answers the request (opening a `.dmg` on Windows and Linux) with no new risk to the journal, since nothing is destroyed. Most images people open are application installers, where the space saved by extracting in place is small; that is a judgement, not a measurement.

In-place extraction is possible at 1 MiB granularity for images made from a folder, and only partly useful for others. Build it as a second step if people ask for it with large images.

Size estimate, not measured, by comparison with the existing format code (`crates/core/src/archive/xz.rs` is 779 lines, `tarxz.rs` 874, `tarzst.rs` 1,176, `rar.rs` 2,807):

- Keep-archive: a chunk reader (koly, property list, `mish`, five chunk types) of about 500 lines, the volume and file-system glue over `hfsplus` and `apfs` of about 400, and tests with real `hdiutil` images built on the macOS runner. About 1,000 lines and two new dependencies (`lzfse_rust`, plus `hfsplus` and `apfs` from the same repository).
- In place, on top: the checksum pre-pass, the chunk ownership map, punching, journal fields for punched chunks, resume and crash tests. About 1,500 more lines, closer to `rar.rs` in size.
