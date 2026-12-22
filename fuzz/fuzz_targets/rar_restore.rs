#![no_main]

use libfuzzer_sys::fuzz_target;

// UnRAR's RAR 5 decoder restored from a snapshot (the patched UnRAR in
// vendor/unrar-ng-sys). Built only with the rar feature, as the rar target.
fuzz_target!(|data: &[u8]| {
    hatchzip_fuzz::rar_restore(data);
});
