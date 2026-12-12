#![no_main]

use libfuzzer_sys::fuzz_target;

// The ZIP name encoding detection and the readings it chooses between, on
// their own: an archive around the names would spend most mutations on its
// headers.
fuzz_target!(|data: &[u8]| {
    hatchzip_fuzz::names(data);
});
