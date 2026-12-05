//! A program header table from a file nobody checked.
#![no_main]

use jk_core::elf::{Elf, Machine};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    for machine in [Machine::X86_64, Machine::Aarch64] {
        let Ok(elf) = Elf::parse(data, machine) else {
            continue;
        };
        // The loader reads this many bytes of headers: never more than
        // the bound it promises.
        assert!(elf.phdr_bytes() <= jk_core::elf::MAX_PHDRS * 56);
        let table = usize::try_from(elf.phoff)
            .ok()
            .and_then(|at| data.get(at..))
            .unwrap_or(&[]);
        if let Ok(segments) = elf.segments(table, data.len() as u64) {
            for segment in segments {
                core::hint::black_box(&segment);
            }
        }
    }
});
