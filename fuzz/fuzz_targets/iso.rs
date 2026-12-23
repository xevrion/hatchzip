#![no_main]

use libfuzzer_sys::fuzz_target;

// ISO 9660 and UDF images, given as their sectors that are not empty.
fuzz_target!(|data: &[u8]| {
    hatchzip_fuzz::iso(data);
});
