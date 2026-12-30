#![no_main]

use libfuzzer_sys::fuzz_target;

// A .deb, the ar archive people have.
fuzz_target!(|data: &[u8]| {
    hatchzip_fuzz::check("a.deb", data);
});
