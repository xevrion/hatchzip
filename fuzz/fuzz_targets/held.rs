#![no_main]

use libfuzzer_sys::{fuzz_mutator, fuzz_target};

// The progress files of an archive handed over open.
fuzz_target!(|data: &[u8]| {
    hatchzip_fuzz::records::held(data);
});

fuzz_mutator!(|data: &mut [u8], size: usize, max_size: usize, seed: u32| {
    hatchzip_fuzz::records::mutate::<4>(data, size, max_size, seed, 0, &[0, 3])
});
