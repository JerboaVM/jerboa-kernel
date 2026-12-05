//! Device interrupts.
//!
//! Every device interrupt of the contract's machine is a message-signalled
//! one (MSI-X): the device writes a value to an address and a CPU takes an
//! interrupt. This module hands out those address and value pairs. The
//! kernel is told through [`crate::upcall::jk_irq`] with the number given
//! here.
//!
//! A machine without messages (QEMU's ARM64 `virt` under a hypervisor
//! that has no interrupt translation service) has one wire per device
//! instead, shared by slots four apart.

use crate::arch;

/// One interrupt a device can raise.
#[derive(Debug, Clone, Copy)]
pub struct Msi {
    /// The number the kernel's interrupt handler receives.
    pub irq: u32,
    /// What the device writes, and where: the contents of an MSI-X table
    /// entry.
    pub address: u64,
    pub data: u32,
}

/// Allocates an interrupt, delivered to the boot CPU. `None` when the
/// machine has no way to signal one by message or they are used up.
pub fn msi_alloc() -> Option<Msi> {
    arch::msi_alloc()
}

/// Whether the machine can signal interrupts by message at all.
pub fn msi_supported() -> bool {
    arch::msi_supported()
}

/// The interrupt of the wire that pin `pin` (1 is INTA) of the device in
/// PCI slot `slot` of bus 0 is tied to, enabled and level-triggered, for
/// a machine without messages. `None` where devices have no wires.
pub fn wired(slot: u8, pin: u8) -> Option<u32> {
    arch::wired(slot, pin)
}
