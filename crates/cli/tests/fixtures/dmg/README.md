# UDIF test images

These images were synthesized without mounting a disk. Each partition has one compressed run and an end marker, wrapped in an XML blkx array and a version 4 koly trailer.

- `multi.dmg` has an HFSX partition (bzip2) from `hfsplus` 0.7.0's `HfsPlusImageBuilder`, with executable `hello` and symbolic link `link` pointing to it, followed by the APFS partition below (XZ).
- `sealed.dmg` holds the sealed APFS container (LZFSE) from `apfs` 0.6.0's `tests/containers.rs`, with the directory record for the deliberately truncated file `short` omitted before sealing. File `f` has a hole between its extents. File `z` uses decmpfs.
- `encrypted.dmg` holds the same test builder's `container(&[Some(data())])` (zlib). The volume flags indicate encryption.

The four hdiutil images were made with `hdiutil create -srcfolder src -volname Sample`, using `-fs HFS+ -format UDZO` for `hfs.dmg`, `-fs APFS -format ULFO` for `apfs.dmg`, `-fs HFS+ -format UDBZ` for `udbz.dmg` and `-fs APFS -format ULMO` for `ulmo.dmg`. The source was an executable `sub/hello` containing `hello from a disk image` and a newline, modified at 2024-01-01 21:34:05 UTC, and a symbolic link `link` to `sub/hello`.

`big.dmg` and `bad.dmg` are zlib-compressed HFSX partitions made with the same builder. The former holds a file of 2 MiB of X bytes and the latter has an invalid `..` file name.
