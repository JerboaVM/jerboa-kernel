//! Access to the application's memory.
//!
//! User addresses are data from outside: any of them may be unmapped, read
//! only, or point into the kernel. The copies here check the range and run in
//! a routine the trap handler knows, so a fault that cannot be resolved makes
//! the copy fail instead of crashing the kernel.

use crate::addr::{PAGE_SIZE, PhysAddr, USER_END};
use crate::arch;

/// The user address range was not accessible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadAddress;

fn check(addr: usize, len: usize) -> Result<(), BadAddress> {
    match addr.checked_add(len) {
        Some(end) if end <= USER_END => Ok(()),
        _ => Err(BadAddress),
    }
}

/// Copies `dst.len()` bytes from user address `src`.
pub fn copy_in(dst: &mut [u8], src: usize) -> Result<(), BadAddress> {
    check(src, dst.len())?;
    // SAFETY: the user range is below `USER_END`, the kernel buffer is valid
    // for writes, and `copy_user` turns faults into a non-zero result.
    let failed = unsafe { from_user(dst.as_mut_ptr(), src, dst.len()) };
    if failed == 0 { Ok(()) } else { Err(BadAddress) }
}

fn check_word(addr: usize) -> Result<(), BadAddress> {
    // An unaligned word could straddle two pages and would not be atomic.
    if !addr.is_multiple_of(4) {
        return Err(BadAddress);
    }
    check(addr, 4)
}

/// Reads the 32-bit word at user address `addr` in one atomic load: what a
/// futex compares, where a byte-by-byte copy could see half of an update.
pub fn load_u32(addr: usize) -> Result<u32, BadAddress> {
    check_word(addr)?;
    let mut value = 0;
    // SAFETY: an aligned user word below `USER_END`; faults are fixed up.
    let failed = unsafe { arch::user_load32(addr as *const u32, &mut value) };
    if failed == 0 {
        Ok(value)
    } else {
        Err(BadAddress)
    }
}

/// Stores `new` in the word at user address `addr` if it holds `expected`,
/// atomically with respect to the application's own atomic operations.
/// Returns what the word held: `expected` when the store happened.
pub fn compare_exchange_u32(addr: usize, expected: u32, new: u32) -> Result<u32, BadAddress> {
    check_word(addr)?;
    let mut seen = expected;
    // SAFETY: as in `load_u32`.
    let failed = unsafe { arch::user_cas32(addr as *mut u32, &mut seen, new) };
    if failed == 0 {
        Ok(seen)
    } else {
        Err(BadAddress)
    }
}

/// Copies `src` to user address `dst`.
pub fn copy_out(dst: usize, src: &[u8]) -> Result<(), BadAddress> {
    check(dst, src.len())?;
    // SAFETY: as in `copy_in`, in the other direction.
    let failed = unsafe { to_user(dst, src.as_ptr(), src.len()) };
    if failed == 0 { Ok(()) } else { Err(BadAddress) }
}

fn check_frame(pa: PhysAddr, off: usize, len: usize) {
    assert!(
        (pa.0 as usize).is_multiple_of(PAGE_SIZE) && off <= PAGE_SIZE && len <= PAGE_SIZE - off,
        "frame access out of bounds"
    );
}

/// Copies `len` bytes from user address `src` into the frame at `pa`,
/// from byte `off` of it: a write to a file, straight into the page
/// cache. The frame is one the caller owns or shares (the contract of
/// [`crate::frame`]).
pub fn copy_in_frame(pa: PhysAddr, off: usize, src: usize, len: usize) -> Result<(), BadAddress> {
    check_frame(pa, off, len);
    check(src, len)?;
    // SAFETY: the destination is inside one frame of the direct map that
    // the caller holds; the user range is below `USER_END` and faults in
    // it are turned into a non-zero result. Nothing borrows the frame as
    // a Rust reference, so a concurrent reader sees bytes, old or new.
    let failed = unsafe { from_user(pa.as_ptr::<u8>().add(off), src, len) };
    if failed == 0 { Ok(()) } else { Err(BadAddress) }
}

/// Copies `len` bytes from byte `off` of the frame at `pa` to user
/// address `dst`: a read of a file, straight from the page cache.
pub fn copy_out_frame(dst: usize, pa: PhysAddr, off: usize, len: usize) -> Result<(), BadAddress> {
    check_frame(pa, off, len);
    check(dst, len)?;
    // SAFETY: as in `copy_in_frame`, in the other direction.
    let failed = unsafe { to_user(dst, pa.as_ptr::<u8>().add(off), len) };
    if failed == 0 { Ok(()) } else { Err(BadAddress) }
}

/// Copies from the application. Returns 0, or non-zero when an access
/// faulted and could not be resolved.
///
/// # Safety
/// `dst` is valid for `len` bytes and `src..src + len` is below `USER_END`.
#[cfg(not(target_family = "wasm"))]
unsafe fn from_user(dst: *mut u8, src: usize, len: usize) -> usize {
    // SAFETY: the caller's contract; faults are fixed up.
    unsafe { arch::copy_user(dst, src as *const u8, len) }
}

/// Copies to the application; as [`from_user`], in the other direction.
#[cfg(not(target_family = "wasm"))]
unsafe fn to_user(dst: usize, src: *const u8, len: usize) -> usize {
    // SAFETY: the caller's contract; faults are fixed up.
    unsafe { arch::copy_user(dst as *mut u8, src, len) }
}

// On WebAssembly the application's memory is not in the kernel's address
// space: the copy walks the page table, so it must know which side is the
// application's.
#[cfg(target_family = "wasm")]
use arch::{from_user, to_user};
