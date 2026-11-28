//! Fuzzes `nibkeep_fuzz::merge`.

#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| nibkeep_fuzz::merge(data));
