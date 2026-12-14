#![no_main]

use libfuzzer_sys::fuzz_target;

// The xz container and its block decoding on their own, without a tar
// inside to reach: a mutation that breaks the tar no longer ends the run
// before the blocks after it are read.
fuzz_target!(|data: &[u8]| {
    hatchzip_fuzz::xz(data);
});
