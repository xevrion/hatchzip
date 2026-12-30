# ZIP editing

`hatchzip edit` works on a single ZIP. Keep enough free space in the archive folder for the entire replacement. The original and all files being added stay in place while the replacement is written.

```sh
hatchzip edit photos.zip --rename cover.jpg=album/cover.jpg --remove 'drafts/**' --dry-run
hatchzip edit photos.zip --rename cover.jpg=album/cover.jpg --remove 'drafts/**' --add index.txt
```

Removal and rename rules refer to the original names. A folder rename changes only its explicit directory entry. To move a tree, rename each file. A missing match or conflicting edit stops the command. To replace a file, remove its old entry and add the new file under that name in the same command. Names must be unique even after case folding and Unicode normalization.

## Verification and replacement

HatchZip checks the central directory against the local headers and data descriptors and decodes every original entry, including those selected for removal. A dry run ends after these checks and validation of the proposed names and source paths.

The command copies retained compressed data, descriptors, timestamps, extra fields and comments directly. It changes both copies of a renamed entry's name and updates central directory offsets. New files use the ZIP writer from `pack`. If any original entry is encrypted, the same password must open all encrypted entries. New files then use WinZip AES-256. A password supplied for a plain ZIP does not enable encryption.

HatchZip flushes the temporary ZIP, checks its directory and planned names, then decodes each entry to check sizes and CRCs or AES authentication. Only then does it rename the new ZIP over the original and request a directory flush. A directory flush failure is reported after replacement.

Ctrl+C cancels the edit and removes the partial copy. A crash can leave `photos.zip.hatchzip-edit` and its `.owner` record. Cleanup checks the original and temporary file identities against that record. If the record is missing or does not match, move the files aside and inspect them before retrying. Check the name before confirming `hatchzip edit photos.zip --cleanup`. This removes the temporary file. Repeat the original command to start again.

## Limits

Split or spanned ZIPs, self-extracting prefixes, unaccounted bytes, links, ambiguous or unsafe names, non-UTF-8 names and entries that cannot be decoded are refused. A rename is also refused if an extra field carries a separate Unicode path. An entry with a legacy comment that is invalid UTF-8 can only be renamed to an ASCII name. Finish or restore any pending extraction or pack before editing. An entry with a classic offset cannot be moved beyond its range. Existing ZIP64 offsets and sizes are supported. Editing 7z and RAR archives is unsupported.
