#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    hlouis_fuzz::fuzz_dialogs_model(data);
});
