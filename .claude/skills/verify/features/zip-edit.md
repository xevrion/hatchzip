# Edit a ZIP

Run `hatchzip-ctl drive zip-edit` after launch. Check that preview and a crash
during raw copy preserve every original byte. Clean up the interrupted copy and its ownership record. On POSIX,
send SIGINT after the copy starts and check exit 130, the unchanged original
and removal of both side files. Add a file, remove a wildcard match and rename a file into a folder. Check
the owner, group, mode and a user attribute on POSIX. Check the listing and data with unzip when available, then extract in place and
compare the tree with the expected files.
