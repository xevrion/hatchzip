# ZIP editing

`hatchzip edit` works on a single ZIP. Keep enough free space in the archive folder for the entire replacement. The original and all files being added stay in place while the replacement is written. HatchZip checks free space before creating either side file, including on a dry run. It counts the retained records, the largest compressed size allowed for each addition, the new directory, the ownership record, copied extended attributes and a reserve. The default reserve is 2 GB. Use `--keep-free SIZE` to change it. A shortfall returns exit status 3.

```sh
hatchzip edit photos.zip --rename cover.jpg=album/cover.jpg --remove 'drafts/**' --dry-run
hatchzip edit photos.zip --rename cover.jpg=album/cover.jpg --remove 'drafts/**' --add index.txt
```

Removal and rename rules refer to the original names. A folder rename changes only its explicit directory entry. To move a tree, rename each file. Names and paths may hold `=`: `--rename` splits where the left side is an entry, and `--add` where it is a file. A missing match or conflicting edit stops the command. To replace a file, remove its old entry and add the new file under that name in the same command. Names must be unique even after case folding and Unicode normalization.

## Verification and replacement

HatchZip checks the central directory against the local headers and data descriptors and decodes every original entry, including those selected for removal. A dry run ends after these checks and validation of the proposed names and source paths.

The command copies retained compressed data, descriptors, timestamps, extra fields and comments directly. It changes both copies of a renamed entry's name and updates central directory offsets. New files use the ZIP writer from `pack`. If any original entry is encrypted, the same password must open all encrypted entries. New files then use WinZip AES-256. A password supplied for a plain ZIP does not enable encryption.

HatchZip flushes the temporary ZIP, checks its directory and planned names, then decodes each entry to check sizes and CRCs or AES authentication. Only then does it rename the new ZIP over the original and request a directory flush. A directory flush failure is reported after replacement.

Declining the prompt or pressing Ctrl+C returns exit status 130. An interrupted write removes the partial copy. A crash can leave preparation files or `photos.zip.hatchzip-edit` and its `.owner` record. The same cleanup command handles either stage. Cleanup checks both file identities, the reserved size and a random token stored at the end of the temporary file. Before removing the token, HatchZip records the verified ZIP’s length and SHA-256 digest and flushes the record. Cleanup checks those values if the token has already been removed. If cleanup cannot confirm ownership, move the files aside and inspect them before retrying. Check the name before confirming `hatchzip edit photos.zip --cleanup`. This removes the temporary file. Run `hatchzip list photos.zip` before deciding which changes remain. A crash may have happened after replacement, and repeating a wildcard removal could delete newly added files.

## Metadata of the ZIP file

Replacement creates a new file. Its modification time changes and other hard links still refer to the original. Archive entry timestamps and comments are separate from this file metadata.

- On Unix, HatchZip copies the owner, group and permissions. If setting a different owner or group fails, the edit stops before replacement.
- On macOS, HatchZip requests the original ACL and extended attributes, including Finder tags and quarantine, through the system file copy operation.
- On Linux and Android, it copies user extended attributes and the POSIX access ACL where supported. It does not transfer security labels, file capabilities or other privileged attributes.
- On Windows, the new file inherits directory security settings. Editing requires write access, so read-only ZIPs are refused. HatchZip copies the download mark where streams are supported. It does not copy custom ACLs or other alternate data streams.

## Limits

Split or spanned ZIPs, self-extracting prefixes, unaccounted bytes, links, ambiguous or unsafe names, non-UTF-8 names and entries that cannot be decoded are refused. A rename is also refused if an extra field carries a separate Unicode path. A legacy entry with non-ASCII name or comment bytes cannot be renamed to a non-ASCII name. Finish or restore any pending extraction or pack before editing. An entry with a classic offset cannot be moved beyond its range. Existing ZIP64 offsets and sizes are supported. Editing 7z and RAR archives is unsupported.
