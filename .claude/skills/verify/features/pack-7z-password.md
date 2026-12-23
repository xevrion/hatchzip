# Pack an encrypted 7z

`hatchzip pack --format 7z --keep-source --encrypt` writes a 7z archive whose file blocks and index are encrypted with AES-256. Only the same password lists or extracts it, and the archive is never changed by a run that fails to prove the password.

## Sub-features

- `pack-7z-check` prints the plan with the encryption named and writes nothing.
- `pack-7z-encrypt` packs a folder into an encrypted `.7z` and keeps the folder unchanged.
- `pack-7z-hidden-names` keeps the entry names and index unreadable without the password.
- `pack-7z-independent` has 7-Zip verify and extract the archive with the password and refuse a wrong one.
- `pack-7z-password-only` has HatchZip refuse a missing or wrong password with status 5, leaving the archive and output untouched, then extract it in place with the password.

## How to get to it (user POV)

- Run `hatchzip pack <folder> --format 7z --keep-source --encrypt --check` to see the plan without writing.
- Run `hatchzip pack <folder> --format 7z --keep-source --encrypt -o <archive.7z>`, with the password typed twice or given by `--password-file`, `--password-stdin`, `--password` or `HATCHZIP_PASSWORD` with `--encrypt`.
- Open the result with `hatchzip extract <archive.7z> -o <folder>` and the same password, or with 7-Zip `t`/`x -p<password>`.

## Driving it with hatchzip-ctl

Preconditions:

- `hatchzip-ctl doctor` reports `"ok": true`.
- `7zz`/`7z` on PATH adds the independent-reader proof; without it the drive records that 7-Zip was skipped and still checks HatchZip.

- **Generate.** Run `hatchzip-ctl drive pack-7z-password`. The helper builds a deterministic 16-file folder and keeps a pristine copy for comparison.
- **Check.** `hatchzip pack --format 7z --keep-source --check --encrypt <folder> -o <archive>` exits 0, names AES-256, writes no archive and changes no source file.
- **Pack.** The same pack without `--check`, with `HATCHZIP_PASSWORD`, exits 0, leaves the folder unchanged and leaves no `.hatchzip-pack-part` file.
- **Names hidden.** The raw archive contains neither the UTF-8 nor the UTF-16LE bytes of `readme.txt` or `data/random1.bin`.
- **Independent reader.** Where 7-Zip is installed, `7zz t -p<password>` prints `Everything is Ok`, a wrong password exits nonzero, and `7zz x -p<password>` extracts every file identical to the pristine copy.
- **HatchZip only.** `hatchzip extract` without a password and with a wrong password both exit 5 and leave the archive's SHA-256 and the output untouched. With the password it removes the archive and reproduces every file byte for byte.

## Gotchas

- The password is generated per run; never write a fixed password into the driver.
- 7z packing still requires `--keep-source`; `--remove-sources`, `--store` and `--level` stay refused before writing.
- `7zz t` without a password can sit at an interactive prompt; the drive only passes a wrong password explicitly.
