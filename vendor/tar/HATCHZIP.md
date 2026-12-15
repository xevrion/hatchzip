# tar 0.4.46, modified for HatchZip

This is the library source and licenses from the crates.io release of
[tar 0.4.46](https://crates.io/crates/tar/0.4.46), with its original Cargo
manifest. The package checksum is
`3f6221d9a6003c78398e3b239969f352578258df48c8eb051caadae0015bc840`.
The workspace and fuzz builds select this copy through `[patch.crates-io]`.

The parser in `src/pax.rs` takes each record by its declared byte length
instead of splitting at LF. A PAX value can contain LF, as in a
`SCHILY.xattr` record written by bsdtar. Lengths, the final newline and
the key/value separator are still checked. See HatchZip issue #712 and
[the upstream tar-rs discussion](https://github.com/alexcrichton/tar-rs/issues/452).

Remove this patch when a release of tar-rs includes the fix. Cargo installs
from crates.io ignore the workspace patch and retain the dependency's
published behavior until then.
