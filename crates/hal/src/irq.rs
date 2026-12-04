//! Device interrupts.
//!
//! Every device interrupt of the machine is a message-signalled one
//! (MSI-X): the device writes a value to an address and a CPU takes an
//! interrupt. This module hands out those address and value pairs. The
//! kernel is told through [`crate::upcall::jk_irq`] with the number given
//! here.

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
