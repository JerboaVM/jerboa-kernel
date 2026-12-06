//! An image's manifest, as anyone who made the image could have written it.
//!
//! The kernel reads it before it runs anything. Whatever the bytes, the
//! reader answers with a manifest or an error, and a manifest it accepts
//! is written back as the same manifest.
#![no_main]

use std::sync::Arc;

use jk_core::block::BlockDevice;
use jk_core::block::crash::MemDisk;
use jk_core::manifest::{self, Manifest};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(m) = Manifest::decode(data) {
        // Under the fuzzer the checksum is not looked at, so what was
        // accepted is written again and must read back the same.
        if let Ok(bytes) = m.encode() {
            assert_eq!(Manifest::decode(&bytes).unwrap(), m);
        }
    }
    // The same bytes as the first copy on a disk, with the second copy
    // left empty: the reader takes what is there or refuses.
    let disk = MemDisk::new(64);
    let mut sectors = vec![0u8; manifest::ROOM];
    let n = data.len().min(manifest::ROOM);
    sectors[..n].copy_from_slice(&data[..n]);
    disk.write(1, &sectors).unwrap();
    let disk: Arc<dyn BlockDevice> = Arc::new(disk);
    let _ = manifest::load(&*disk);
});
