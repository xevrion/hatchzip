#![no_main]

use libfuzzer_sys::{fuzz_mutator, fuzz_target};

// The journal and record of a run whose volumes are in several folders.
fuzz_target!(|data: &[u8]| {
    hatchzip_fuzz::records::volumes(data);
});

fuzz_mutator!(|data: &mut [u8], size: usize, max_size: usize, seed: u32| {
    hatchzip_fuzz::records::mutate::<4>(data, size, max_size, seed, 0, &[0, 1])
});
