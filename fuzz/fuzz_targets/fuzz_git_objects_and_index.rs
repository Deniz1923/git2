#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    git2_core::fuzz_targets::fuzz_git_objects_and_index(data);
});
