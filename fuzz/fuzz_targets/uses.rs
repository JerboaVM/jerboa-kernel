//! A program nobody checked, read for the system calls it makes.
#![no_main]

use jk_core::abi::uses::scan;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok((_, uses)) = scan(data) {
        // Every number read is one a call could have.
        assert!(uses.numbers.iter().all(|n| *n < 1024));
    }
});
