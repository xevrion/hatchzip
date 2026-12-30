#![no_main]

use libfuzzer_sys::{fuzz_mutator, fuzz_target};

fuzz_target!(|data: &[u8]| {
    hatchzip_fuzz::journal(data);
});

fuzz_mutator!(|data: &mut [u8], size: usize, max_size: usize, seed: u32| {
    hatchzip_fuzz::records::mutate::<4>(data, size, max_size, seed, 0, &[0])
});
