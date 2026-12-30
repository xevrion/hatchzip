#![no_main]

use libfuzzer_sys::fuzz_target;

// Built with the rar feature in CI, so RAR volumes are read too.
fuzz_target!(|data: &[u8]| {
    hatchzip_fuzz::split(data);
});
