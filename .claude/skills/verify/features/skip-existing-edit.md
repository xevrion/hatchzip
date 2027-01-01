# Skip after an edit

Run `hatchzip-ctl launch`, then `hatchzip-ctl drive skip-existing-edit`.

The driver stops a tar extraction before the original goes back, edits the extracted file and restores its modification time. Resume must name both files and preserve their bytes. After moving the edit away, the same command must restore the original, keep the other extracted entry and clean up the archive and progress files.
