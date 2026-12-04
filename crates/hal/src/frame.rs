//! Access to the contents of physical frames.
//!
//! These functions are safe to call but rely on a contract the compiler
//! cannot check: the address must be of a frame the caller got from the frame
//! allocator and still owns (or shares). The frame allocator and the code
//! that tracks frame ownership are, for that reason, part of the audited
//! base even though they are written in safe Rust.

use crate::addr::{PAGE_SIZE, PhysAddr};

fn check(pa: PhysAddr, off: usize, len: usize) {
    assert!(
        pa.0 as usize % PAGE_SIZE == 0 && off <= PAGE_SIZE && len <= PAGE_SIZE - off,
        "frame access out of bounds"
    );
}

/// Fills a frame with zeroes.
pub fn zero(pa: PhysAddr) {
    check(pa, 0, PAGE_SIZE);
    // SAFETY: a whole owned frame in the direct map (module contract).
    unsafe { core::ptr::write_bytes(pa.as_ptr::<u8>(), 0, PAGE_SIZE) };
}

/// Copies a whole frame.
pub fn copy(dst: PhysAddr, src: PhysAddr) {
    check(dst, 0, PAGE_SIZE);
    check(src, 0, PAGE_SIZE);
    assert!(dst != src);
    // SAFETY: two distinct whole frames in the direct map (module contract).
    unsafe { core::ptr::copy_nonoverlapping(src.as_ptr::<u8>(), dst.as_ptr::<u8>(), PAGE_SIZE) };
}

/// Reads `buf.len()` bytes at `off` in the frame.
pub fn read(pa: PhysAddr, off: usize, buf: &mut [u8]) {
    check(pa, off, buf.len());
    // SAFETY: the range is inside one frame of the direct map; `buf` is a
    // kernel buffer and cannot overlap a frame the caller reads from.
    unsafe {
        core::ptr::copy_nonoverlapping(pa.as_ptr::<u8>().add(off), buf.as_mut_ptr(), buf.len())
    };
}

/// Writes `buf` at `off` in the frame.
pub fn write(pa: PhysAddr, off: usize, buf: &[u8]) {
    check(pa, off, buf.len());
    // SAFETY: as in `read`, in the other direction.
    unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), pa.as_ptr::<u8>().add(off), buf.len()) };
}

/// Copies `len` bytes of the boot payload at `src` into the frame at `off`.
/// `src..src + len` must lie inside the payload.
pub fn write_from_phys(pa: PhysAddr, off: usize, src: PhysAddr, len: usize) {
    check(pa, off, len);
    // SAFETY: the destination range is inside one owned frame; the source is
    // the boot payload, which is in the direct map and never a frame of the
    // allocator, so the two cannot overlap.
    unsafe { core::ptr::copy_nonoverlapping(src.as_ptr::<u8>(), pa.as_ptr::<u8>().add(off), len) };
}

/// Reads bytes from physical memory that is not a frame of the allocator:
/// the boot payload. `pa..pa + buf.len()` must lie inside RAM.
pub fn read_phys(pa: PhysAddr, buf: &mut [u8]) {
    // SAFETY: the caller reads the boot payload, which the boot code keeps
    // out of the allocator and which is in the direct map.
    unsafe { core::ptr::copy_nonoverlapping(pa.as_ptr::<u8>(), buf.as_mut_ptr(), buf.len()) };
}
