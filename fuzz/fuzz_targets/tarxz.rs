#![no_main]

use libfuzzer_sys::fuzz_target;

// Named .tar.xz like the other compressed tars. The xz magic alone already
// picks this reader, and it refuses a stream that holds no tar.
fuzz_target!(|data: &[u8]| {
    hatchzip_fuzz::check("a.tar.xz", data);
});
