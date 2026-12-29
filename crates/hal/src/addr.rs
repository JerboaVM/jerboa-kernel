//! The kernel's view of the address space, the same on both architectures.
//!
//! ```text
//! 0x0000_0000_0000_0000 .. USER_END      the application
//! PHYS_OFFSET ..                         all physical memory, at a fixed offset
//! KSTACK_BASE ..                         kernel stacks, each below a guard
//! MMIO_BASE ..                           device registers
//! KERNEL_BASE ..                         the kernel image
//! ```

/// Bytes in a page frame.
pub const PAGE_SIZE: usize = 4096;
/// `log2(PAGE_SIZE)`.
pub const PAGE_SHIFT: usize = 12;
/// First address the application cannot map.
pub const USER_END: usize = 0x0000_7fff_ffff_f000;
/// Where physical address 0 appears in kernel space.
#[cfg(not(target_family = "wasm"))]
pub const PHYS_OFFSET: usize = 0xffff_8000_0000_0000;
/// On WebAssembly the kernel has one address space, the module's linear
/// memory, and a physical address is an address in it.
#[cfg(target_family = "wasm")]
pub const PHYS_OFFSET: usize = 0;
/// Start of the kernel stack area.
pub const KSTACK_BASE: usize = 0xffff_c000_0000_0000;
/// Start of the area device registers are mapped in.
pub const MMIO_BASE: usize = 0xffff_d000_0000_0000;
/// Start of the 2 GiB the kernel image is linked in.
pub const KERNEL_BASE: usize = 0xffff_ffff_8000_0000;

/// A physical address.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub struct PhysAddr(pub u64);

impl PhysAddr {
    /// Page frame number of this address.
    pub const fn pfn(self) -> usize {
        (self.0 >> PAGE_SHIFT) as usize
    }

    /// Address of the first byte of frame `pfn`.
    pub const fn from_pfn(pfn: usize) -> Self {
        Self((pfn as u64) << PAGE_SHIFT)
    }

    /// Pointer to this address in the direct map.
    pub(crate) fn as_ptr<T>(self) -> *mut T {
        (PHYS_OFFSET + self.0 as usize) as *mut T
    }
}

/// Rounds `v` down to a multiple of `align` (a power of two).
pub const fn align_down(v: usize, align: usize) -> usize {
    v & !(align - 1)
}

/// Rounds `v` up to a multiple of `align` (a power of two).
pub const fn align_up(v: usize, align: usize) -> usize {
    (v + align - 1) & !(align - 1)
}
