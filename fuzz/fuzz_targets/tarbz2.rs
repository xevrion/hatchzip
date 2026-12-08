#![no_main]

use libfuzzer_sys::fuzz_target;

// Named .tar.bz2 so any bzip2 stream reaches the compressed tar reader, even
// when what it decodes to no longer looks like a tar.
fuzz_target!(|data: &[u8]| {
    hatchzip_fuzz::check("a.tar.bz2", data);
});
