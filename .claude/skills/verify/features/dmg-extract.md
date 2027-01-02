# Extract a DMG

Run `hatchzip-ctl drive dmg-extract`. The driver copies the synthesized LZFSE image from the CLI fixtures into its scratch directory. It lists and tests the image, checks the in-place refusal, then extracts with `--keep-archive`. Both the sparse file and the compressed file must match byte for byte, the image must match the fixture and no progress files may remain. No disk is mounted.
