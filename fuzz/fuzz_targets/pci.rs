//! The configuration space of a device: 256 bytes the VMM chose.
#![no_main]

use jk_core::pci::{self, Bar, CONFIG_SIZE, Config};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut raw = [0u8; CONFIG_SIZE];
    let len = data.len().min(CONFIG_SIZE);
    raw[..len].copy_from_slice(&data[..len]);
    let config = Config(raw);
    core::hint::black_box((
        config.present(),
        config.vendor(),
        config.device(),
        config.command(),
        config.is_endpoint(),
        config.virtio_type(),
        config.interrupt_pin(),
    ));
    for index in 0..6 {
        if let Bar::Memory { addr, wide } = config.bar(index) {
            core::hint::black_box((addr, wide));
        }
    }
    // A list of capabilities may point anywhere, also at itself: walking
    // it ends.
    let mut seen = 0;
    for (id, at) in config.capabilities() {
        assert!(at < CONFIG_SIZE);
        core::hint::black_box(id);
        seen += 1;
        assert!(seen <= CONFIG_SIZE, "the capability list does not end");
    }
    for off in (0..CONFIG_SIZE).step_by(4) {
        core::hint::black_box(config.is_window(off));
    }
    if let Ok(layout) = pci::virtio_layout(&config) {
        core::hint::black_box(&layout);
    }
});
