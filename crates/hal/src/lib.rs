//! The hardware layer of the Jerboa kernel.
//!
//! This is the only crate of the kernel that may use `unsafe`. It owns what
//! cannot be expressed in safe Rust: boot, page tables, the context switch,
//! trap entry, the kernel heap, access to physical frames and to user memory,
//! and the device registers. Everything above it (`jk-kernel`) is
//! `#![forbid(unsafe_code)]` and reaches the machine only through the safe
//! functions exported here.
//!
//! Each `unsafe` block states the invariant it relies on. Two contracts
//! cannot be checked by the compiler and are stated where they apply:
//! physical addresses given to [`frame`] and [`paging`] must come from the
//! frame allocator, and a [`thread::Context`] is run by one CPU at a time
//! (enforced at run time).
#![no_std]

extern crate alloc;

pub mod addr;
pub mod boot;
pub mod console;
pub mod cpu;
pub mod dma;
pub mod frame;
pub mod heap;
pub mod irq;
pub mod paging;
pub mod power;
pub mod sync;
pub mod thread;
pub mod time;
pub mod upcall;
pub mod user;
pub mod vdso;

#[cfg(target_arch = "aarch64")]
#[path = "arch/aarch64/mod.rs"]
mod arch;
#[cfg(target_arch = "x86_64")]
#[path = "arch/x86_64/mod.rs"]
mod arch;

pub use arch::TrapFrame;
pub use arch::backtrace;

/// Prints to the kernel console.
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => { $crate::console::print(format_args!($($arg)*)) };
}

/// Prints a line to the kernel console.
#[macro_export]
macro_rules! println {
    () => { $crate::console::print(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::console::print(format_args!("{}\n", format_args!($($arg)*))) };
}
