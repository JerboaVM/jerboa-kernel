//! The machine code of the vDSO and the clock it reads.
//!
//! The functions are written in assembly (`arch/*/vdso.s`) and assembled
//! into the kernel image as data; the kernel copies them into the image it
//! builds for the application. They never run in the kernel.

use crate::arch;

/// What the kernel needs to build the vDSO image for this architecture.
pub struct Code {
    /// `e_machine` of the image.
    pub machine: u16,
    /// The symbol version the functions are exported under, as on Linux.
    pub version: &'static str,
    /// The functions' machine code, position independent.
    pub text: &'static [u8],
    /// Exported functions: name, offset in `text`, size.
    pub symbols: [(&'static str, usize, usize); 3],
    /// Offset in `text` of the code a signal handler returns through.
    pub sigreturn: usize,
}

/// How far below the start of the code its data page is. The assembly
/// assumes this: the code at offset 0x800 of the page that follows the
/// data page.
pub const DATA_BELOW_TEXT: usize = 0x1800;
/// Offset in the data page of the counter value at boot.
pub const DATA_COUNTER_BASE: usize = 0;
/// Offset of the nanoseconds per counter tick, 32.32 fixed point.
pub const DATA_NS_PER_TICK: usize = 8;
/// Offset of what to add to the time since boot for the wall-clock time.
pub const DATA_REALTIME_OFFSET: usize = 16;

/// The code for this architecture.
pub fn code() -> Code {
    arch::vdso_code()
}

/// The clock the code reads, as the kernel's own time keeping uses it: the
/// counter value at boot and the nanoseconds per tick (32.32).
pub fn clock() -> (u64, u64) {
    arch::clock_parameters()
}
