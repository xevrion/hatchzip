#![no_main]

use libfuzzer_sys::fuzz_target;

// The index `hatchzip restore` gives an archive cut short.
fuzz_target!(|data: &[u8]| {
    hatchzip_fuzz::restore(data);
});
