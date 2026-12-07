#![no_main]

#[path = "bodies/visual_tools_extra.rs"]
mod visual_tools_extra;

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    hlouis_fuzz::fuzz_visual_tools(data);
    visual_tools_extra::run(data);
});
