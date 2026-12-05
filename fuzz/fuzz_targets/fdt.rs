//! A device tree from a VMM that may be wrong about it.
#![no_main]

use jk_core::fdt::{self, Fdt};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = fdt::total_size(data);
    let Ok(tree) = Fdt::new(data) else {
        return;
    };
    assert!(tree.size() <= data.len());
    tree.reservations().take(64).for_each(drop);
    // Everything the kernel asks a tree, of every node.
    let mut nodes = 0;
    tree.visit(|node, cells| {
        nodes += 1;
        core::hint::black_box((node.name(), node.base_name()));
        for (name, value) in node.props() {
            core::hint::black_box((name, value));
        }
        core::hint::black_box((
            node.prop_u32("phandle"),
            node.prop_u64("clock-frequency"),
            node.prop_str("status"),
            node.is_compatible("arm,gic-v3"),
            node.child_cells(),
        ));
        node.reg(cells).take(64).for_each(drop);
        node.children().take(64).for_each(drop);
        (nodes > 4096).then_some(())
    });
    core::hint::black_box((
        tree.root().is_some(),
        tree.find("/chosen").and_then(|n| n.prop_str("bootargs")),
        tree.find("/cpus/cpu@0").is_some(),
        tree.find_compatible("pci-host-ecam-generic").is_some(),
    ));
});
