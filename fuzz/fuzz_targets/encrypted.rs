#![no_main]

use libfuzzer_sys::fuzz_target;

// ZIP, 7z and, with the rar feature, RAR, opened with the password every
// seed has.
fuzz_target!(|data: &[u8]| {
    hatchzip_fuzz::encrypted(data);
});
