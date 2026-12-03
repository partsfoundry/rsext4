//! The `power_loss` target: `rsext4_fuzz::targets::power_loss` over each input.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| rsext4_fuzz::targets::power_loss(data));
