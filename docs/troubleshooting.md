# Troubleshooting

This page lists the errors HatchZip prints most often, quoted as the command line prints them, with what each one means and what to do next. Names, sizes and paths in the quotes vary from run to run.

Two rules hold for every error below:

- An extraction that stopped is resumed by running the same command again. HatchZip reads its progress from the journal files next to the archive (`ARCHIVE.hatchzip`, `ARCHIVE.hatchzip-tail` and `ARCHIVE.hatchzip-folders`) and goes on from the last saved point.
- `hatchzip restore ARCHIVE` stops an extraction for good where that is still possible: the entries not yet extracted become a normal archive again.

## Not enough space

Before anything is extracted, HatchZip prints a space plan. When the plan does not fit, it stops with:

> Insufficient disk space: 1.2 GB more is required. Free up space or lower --keep-free.

Nothing was modified. Free up space on the destination drive, or lower `--keep-free`, and run the command again.

`--keep-free SIZE` is the space HatchZip leaves free on the destination so the disk never fills completely. The default is `2GB`. Lowering it, for example `--keep-free 500MB`, lets a run use more of the disk; `--keep-free 0` uses all of it.

If the disk fills while a run is going, for example because another program wrote to it, the run stops at its last saved point with a message that starts:

> not enough disk space to continue:

and ends with:

> Progress is saved; free up space and resume the extraction

Free up space, then run the same command again.

`--wait-for-space` waits instead of exiting. The run prints:

> Waiting for more free space on the destination

checks the free space every few seconds, and resumes by itself once there is enough, printing "Enough space is free again. Resuming." The default limit is one hour of waiting; give another as `--wait-for-space=30m`, `--wait-for-space=2h` or a number of seconds. The limit applies to each wait, not to the whole run. When it runs out, the run prints "Gave up waiting for space. Progress is saved. Run the same command to resume." Ctrl+C stops a wait, and the run stays resumable.

On macOS a run can wait without the option, for up to 60 seconds, after printing "A snapshot held the archive's data." Time Machine's local snapshots keep what the run removes. macOS normally deletes them by itself when space runs short, and the space can take some seconds to come back.

## A journal file does not match

> ARCHIVE.hatchzip-tail does not match its journal

The progress files next to the archive no longer belong together: one of them was edited, replaced by another copy, or restored from a backup taken at a different moment. HatchZip refuses to go on, since resuming from mismatched files could cut the wrong part of the archive. The same check applies to `ARCHIVE.hatchzip-folders`.

Put back the original files if they were moved or copied over. Do not delete them: without them the partly extracted archive can be neither resumed nor restored.

## Something is a link

> ARCHIVE is a link. HatchZip changes the archive file itself, so open the file the link points to instead. Nothing was modified

HatchZip shrinks the archive file as it extracts, so it refuses to work through a symbolic link, which could point at any file. Run the command on the file the link points to.

During a run, folders and files in the output folder must not be replaced by links. A resume that finds one stops with a message such as:

> 'game/data' is a link, and this one would be created through it

or, while it sets folder times and permissions at the end, `PATH is a link`. Remove the link, put the real folder back if it was moved, and run the same command again.

## A damaged entry

When an entry's data does not decode, the run stops and prints:

> The data of this entry did not decode. Progress is saved.

followed by the ways on. A single failure can be a read error rather than damage, so run the same command again first. If it stops at the same entry again, the entry is damaged in the archive.

To go on without it, run the command again with `--skip-damaged`. What decodes of each damaged entry is saved under its name plus `.damaged`, never under its own name, and the run continues. At the end HatchZip lists every such entry, for example:

> 'a.txt' is damaged in the archive and was not extracted whole: what decoded of it is saved as 'a.txt.damaged'

leaves the list in the output folder as `hatchzip-damaged-entries.txt`, prints "Extraction complete except for the damaged entries", and exits with status 6.

`--skip-damaged` cannot be undone unless the archive is kept: the data of a damaged entry is removed from the archive like every other entry's, and `restore` cannot bring it back. In a solid 7z block, the files after a point where the decoder itself fails are lost with nothing saved. To stop instead, run `hatchzip restore ARCHIVE`. With `--keep-archive` nothing is removed from the archive.

`--verify-first` checks every entry before anything is extracted. Damage found then stops the run with "the archive is damaged; no files were extracted" before it extracts anything. With `--skip-damaged` as well, the check prints "Damage found before extracting:" with the list of entries that do not verify, and the extraction then goes past them as described above.

A damaged 7z header is refused before anything is extracted:

> this 7z archive's header is inconsistent, so the archive is damaged. Copy or download it again; 7-Zip may still extract the entries it can read

A cut-off `.tar.gz` or `.tar.xz`, and a damaged or cut-off `.tar.bz2` or `.tar.zst`, stops with a message that names the problem and ends with what to do: copy or download the archive again, and from a copy HatchZip has not extracted from, `gzip -dc ARCHIVE | tar -x` (`xz -dc` for `.tar.xz`, `bzip2 -dc` for `.tar.bz2`, `zstd -dc` for `.tar.zst`) recovers the files before the damage.

## Unsupported methods and features

Archive features HatchZip cannot extract are refused before the archive is touched. Each message says which feature it is, and most say which tool extracts it instead:

- A 7z archive compressed with a method this build does not decode: "this 7z archive uses the ... compression method, which this build does not decode. Nothing was modified; 7-Zip can extract it". For the Zstandard, Brotli, LZ4, LZ5 and Lizard methods the message names 7-Zip ZS instead.
- A 7z archive with deletion records: "this 7z archive contains deletion records (anti-items), which HatchZip cannot extract. The archive was not modified; 7-Zip can extract it".
- A sparse file in a tar archive: "'NAME' is a sparse file, which HatchZip cannot extract. The archive was not modified; GNU tar can extract it". In a `.tar.gz`, the message reads "'NAME' is a sparse file, which is not supported".
- A `.tar.xz` with several xz streams one after another, a SHA-256 check or an unknown filter: the message names the feature and says it "is not supported".
- A RAR archive with junctions, Windows links to an absolute path, or encrypted or split RAR 4 links: "RAR archives with those are not supported yet; other symbolic links are. The archive was not modified; WinRAR or unrar can extract it". A RAR file compressed with a RAR version or encrypted with a method this build does not know: "this build of HatchZip cannot decode", followed by "the latest WinRAR or unrar can extract it".

Extract these archives with the tool the message names, or with the tool that created them.

## A wrong password

An encrypted archive with no password given stops with:

> this archive is password protected

In a terminal, HatchZip asks for the password. A wrong one prints "Incorrect password." and asks again, up to three times. Outside a terminal it prints:

> Pass --password, --password-file or --password-stdin, or set HATCHZIP_PASSWORD when not running in a terminal.

A wrong password given on the command line stops with "incorrect password" and exit status 5. Nothing was modified. When several archives are extracted in one command, the password typed for one is tried on the next; if it does not fit, HatchZip prints "The password typed for an earlier archive does not open this one." and asks again.

## A part is missing from a split archive

> game.part3.rar is missing. Put every volume in one folder and try again. Nothing was modified

Every part of a split archive (`.7z.001`, `.z01`, `.part1.rar` and the like) must be present before extraction starts. Download the missing part and put it next to the others.

Parts kept in different folders or on different drives can be given together with `--parts`, in any order. If one is still not found, the message is:

> game.part3.rar is missing: no part of that name is among the parts given, next to the first part or next to a part given. Give its path too. Nothing was modified

## A file disappeared or was blocked while it was extracted

Before HatchZip cuts any archive data, it reads each extracted file back from disk. If the file is gone or cannot be read, nothing more is cut from the archive, and the run stops. The usual cause is antivirus software, which can remove, quarantine or lock files as they are written.

> 'setup.exe' disappeared while it was extracted.

> 'setup.exe' was blocked by antivirus software after it was extracted, so it could not be read back.

If the archive is trusted, allow the file or exclude the output folder in the antivirus software, then run the same command again. If it is not trusted, `hatchzip restore` makes what is left a normal archive again. When part of the file's archive data was already released, the message says so and asks for the file to be put back, for example from the quarantine, before running again.

> 'setup.exe' could not be read back after it was extracted, because another program has the file open.

Close the program that has the file open, then run the same command again.

## Ctrl+C and resuming

Ctrl+C does not stop a run mid-write. HatchZip prints:

> Pausing after the current batch. Partly written files are redone on resume. Press Ctrl+C again to exit immediately.

and then "Extraction paused. Run the same command to resume." A second Ctrl+C exits at once; the progress saved up to the last batch is kept, and the same command resumes from there. A crash or a power cut behaves the same way. To give up on the extraction instead, run `hatchzip restore ARCHIVE`.

## A file of yours is already there

> a file of yours is already there. Move it away, then run again

The output folder holds a file at a path where the archive has a link, and the file is not one this extraction created. HatchZip never overwrites a file it did not write. Move the file out of the output folder, then run the same command again.

## Not a ZIP, or a ZIP without its index

> this is not a ZIP archive HatchZip can read: invalid Zip archive: Could not find EOCD

The file has a ZIP name but does not start like a ZIP archive, and has no ZIP end record either. It is often another kind of file saved under a `.zip` name, such as an error page from a failed download. Nothing was modified. Download the file again, or check what it is before extracting it.

> this ZIP archive has no index HatchZip can read: it may be cut short, like a download that stopped early. `hatchzip extract --salvage` recovers the entries that are complete without modifying it: invalid Zip archive: Could not find EOCD

The file starts like a ZIP archive, but its index (the central directory at the end) is missing or damaged, usually because the download stopped early. Nothing was modified. Download it again if possible. Otherwise run `hatchzip extract --salvage ARCHIVE`: it reads the archive from the front, writes every entry that is complete and whose checksum matches, lists the rest on screen and in `hatchzip-damaged-entries.txt` in the output folder, and exits with status 6. The archive is only read, never modified.

## Names that differ only in case

> 'A.txt' and 'a.txt' differ only in case, and DIR is not known to keep such names apart; extraction refused. Extract to a folder on a case-sensitive filesystem, or with another program

The archive holds two entries whose names differ only in upper and lower case. Most Windows and macOS drives treat such names as the same file, so one entry would overwrite the other. Nothing was modified. Extract to a folder on a case-sensitive file system, such as a case-sensitive APFS volume or an ext4 drive, where both files are kept, or use another program and choose which file to keep.

## A name that Windows can give another file

> in DIR, Windows also gives files a short name, and the one for 'Documents list.doc' can be 'DOCUME~1.DOC', which is another entry of this archive, so one could replace the other; extraction refused. Extract to a drive without short names, or with another program

On many Windows drives a file with a long name can also be opened by a short one such as `DOCUME~1.DOC`. The archive holds an entry with that very name too, so writing one could overwrite the other. Nothing was modified. Extract to a drive that gives no short names, which `fsutil 8dot3name query D:` tells in an administrator's terminal, or use another program.

## A name that appears twice

> 'same.txt' appears more than once in the archive; extraction refused

The archive holds two entries with the same path, and HatchZip cannot tell which one is meant. `list` and `--only` refuse it the same way. Nothing was modified. Extract it with another program that asks which copy to keep.

## An archive with another hard link

> ARCHIVE has another hard link, which extracting in place would empty as well. Run the command again with --keep-archive to extract it and keep the archive, or extract it with another program

The archive file has a second name elsewhere on the drive (a hard link), and both names share the same data. Extracting in place shrinks that data, so the other name would be emptied too. Nothing was modified. Run the command again with `--keep-archive`, which extracts the files and leaves the archive whole; it needs free space for all extracted files.

## Already partially extracted to another folder

> this archive is already partially extracted to DIR. Complete or restore that extraction first

An earlier extraction of this archive stopped part way, and its progress belongs to the folder DIR, not to the one given with `-o`. A stopped extraction can only continue into the folder it started in. Nothing was modified. Run the command again without `-o`, or with `-o DIR`, to finish it there. To give it up instead, run `hatchzip restore ARCHIVE`: the entries not yet extracted become a normal archive again, and the files already extracted stay in DIR.

## The destination is a file

> the destination DIR is a file, not a folder. Nothing was modified

The path given with `-o` already exists as a file. HatchZip writes into a folder and never replaces a file it did not write. Give another path with `-o`, or move the file away, then run the command again.

## Archive in use by another program or run

> ARCHIVE is in use by another program or HatchZip process

HatchZip opens the archive for itself alone before it changes anything, since two programs cutting the same file would lose data. Another HatchZip run on the same archive holds it, or another program has it open or locked. Nothing was modified. Wait for the other run to finish, or close the program, then run the same command again.

An archive another app hands over already open, as on Android, keeps its progress in a folder of its own, which only one run at a time may use:

> the progress in FOLDER is in use by another HatchZip run

Let the other run finish or stop it, then start again.

`pack` refuses the same way while another run writes the same archive, with "another HatchZip run is writing ARCHIVE", or packs into the same folder with `--remove-sources`, with "another HatchZip run is packing into FOLDER".

## FAT and exFAT drives

FAT32 and exFAT, as on most USB sticks and SD cards, cannot release space inside a file. A ZIP, 7z, RAR or plain tar archive is still extracted in place there: its space is released by shortening the archive from the end. A single compressed stream such as a `.tar.gz` cannot be shortened, and the space plan says:

> note: this drive cannot release space inside a file, so the compressed archive remains whole until extraction completes and room is required for the archive and every extracted file

The required space then counts the whole archive and every extracted file. Free up that much space, or move the archive to a drive formatted as NTFS, APFS or ext4 first.

An archive another app hands over already open, as on Android, is not extracted in place on FAT or exFAT:

> ARCHIVE is on a FAT or exFAT file system, which may give it another file number after a restart, and a stopped extraction in place could then not be continued. Run the command again with --keep-archive to extract it and keep the archive, or extract it with another program

A stopped run continues only on a file with the same number, and these file systems can give a file a new one after the drive is removed and put back. Nothing was modified. Extract with the archive kept, or copy it to a drive with another file system first.

`pack --remove-sources` removes no files from a folder on FAT or exFAT:

> FOLDER is on a FAT file system, which keeps a file's time to two seconds and no time of change, so a file that changed cannot be told from one that did not. HatchZip removes no files there; pack with --keep-source. Nothing was modified

On exFAT the reason reads "an exFAT file system, which keeps no time of change for a file and no log of its own, so a file that changed cannot be told from one that did not". Pack with `--keep-source` and remove the folder yourself once the archive is checked, or move the folder to another drive first.
