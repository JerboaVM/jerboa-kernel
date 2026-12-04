//! Memory shared with devices.
//!
//! A virtio device reads and writes guest memory on its own schedule: the
//! rings of a queue, and the buffers of a request while it is in flight.
//! To Rust that memory is shared with another thread that takes no locks,
//! so it is only ever touched here, through raw pointers and one access at
//! a time, never through a reference. [`Dma`] is such a region; the queue
//! code above it is safe and cannot make the kernel misbehave whatever the
//! device writes, because every value read from a region is treated as
//! input.

use crate::addr::{PAGE_SIZE, PhysAddr};
use crate::upcall;

/// A run of whole frames a device may read and write.
pub struct Dma {
    pa: PhysAddr,
    order: usize,
}

macro_rules! access {
    ($read:ident, $write:ident, $ty:ty) => {
        /// Reads a little-endian value at byte `off`.
        pub fn $read(&self, off: usize) -> $ty {
            self.check(off, size_of::<$ty>());
            // SAFETY: inside the region (checked), which is in the direct
            // map and owned by `self`. Unaligned and volatile: the device
            // may be writing, and whatever is read is valid for an integer.
            <$ty>::from_le(unsafe {
                self.pa
                    .as_ptr::<u8>()
                    .add(off)
                    .cast::<$ty>()
                    .read_volatile()
            })
        }

        /// Writes a little-endian value at byte `off`.
        pub fn $write(&self, off: usize, value: $ty) {
            self.check(off, size_of::<$ty>());
            assert!(
                off % size_of::<$ty>() == 0,
                "unaligned device memory access"
            );
            // SAFETY: as in the read; aligned (checked).
            unsafe {
                self.pa
                    .as_ptr::<u8>()
                    .add(off)
                    .cast::<$ty>()
                    .write_volatile(value.to_le())
            }
        }
    };
}

impl Dma {
    /// Allocates `2^order` zeroed frames.
    pub fn alloc(order: usize) -> Option<Self> {
        Some(Self {
            pa: upcall::jk_frame_alloc(order)?,
            order,
        })
    }

    /// The physical address a device is given.
    pub fn phys(&self) -> PhysAddr {
        self.pa
    }

    /// Bytes in the region.
    pub fn len(&self) -> usize {
        PAGE_SIZE << self.order
    }

    pub fn is_empty(&self) -> bool {
        false
    }

    fn check(&self, off: usize, len: usize) {
        assert!(
            off <= self.len() && len <= self.len() - off,
            "device memory access out of bounds"
        );
    }

    access!(read_u16, write_u16, u16);
    access!(read_u32, write_u32, u32);
    access!(read_u64, write_u64, u64);

    pub fn read_u8(&self, off: usize) -> u8 {
        self.check(off, 1);
        // SAFETY: inside the region, in the direct map, owned by `self`.
        unsafe { self.pa.as_ptr::<u8>().add(off).read_volatile() }
    }

    pub fn write_u8(&self, off: usize, value: u8) {
        self.check(off, 1);
        // SAFETY: as in `read_u8`.
        unsafe { self.pa.as_ptr::<u8>().add(off).write_volatile(value) }
    }

    /// Copies bytes out of the region.
    pub fn read(&self, off: usize, buf: &mut [u8]) {
        self.check(off, buf.len());
        // SAFETY: the source is inside the region; the destination is a
        // distinct, exclusive slice. A device writing meanwhile makes the
        // bytes unpredictable, which a byte slice tolerates.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self.pa.as_ptr::<u8>().add(off),
                buf.as_mut_ptr(),
                buf.len(),
            )
        }
    }

    /// Copies bytes into the region.
    pub fn write(&self, off: usize, buf: &[u8]) {
        self.check(off, buf.len());
        // SAFETY: as in `read`, with the roles exchanged.
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr(), self.pa.as_ptr::<u8>().add(off), buf.len())
        }
    }
}

impl Drop for Dma {
    fn drop(&mut self) {
        upcall::jk_frame_free(self.pa, self.order);
    }
}
