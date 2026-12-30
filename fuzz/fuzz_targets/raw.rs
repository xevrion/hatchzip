#![no_main]

use libfuzzer_sys::fuzz_target;

// One compressed file that is no tar: .gz, .bz2, .xz or .zst. The content
// decides which, so the name says only that it is not a tar.
fuzz_target!(|data: &[u8]| {
    hatchzip_fuzz::check("a.img", data);
});
