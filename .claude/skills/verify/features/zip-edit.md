# Edit a ZIP

Run `hatchzip-ctl drive zip-edit` after launch. Check that a space refusal,
a preview and a crash during raw copy preserve every original byte. Clean
up the interrupted copy and its ownership record. Stop at each preparation
step from creating the first file through removing the ownership trailer.
On POSIX, recreate both hard links left by interrupted publication. Check
that cleanup restores the original folder after each stop. On POSIX, decline the
terminal prompt and interrupt it, then send SIGINT during a write. Check
exit 130, the unchanged original and removal of both side files.

Add a file, remove a wildcard match and rename a file into a folder. Check
the owner, group, mode and a user attribute on POSIX. On macOS, check that
a resource fork counts against available space and survives replacement.
Check the listing and data with unzip when available, then extract in place
and compare the tree with the expected files.
