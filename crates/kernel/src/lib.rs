//! The Jerboa kernel.
//!
//! One application per VM, with the Linux ABI. This crate is safe Rust: it
//! reaches the machine only through `jk-hal`.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use jk_hal::boot::BootInfo;
use jk_hal::{cpu, power, println};

pub mod debug;
pub mod mm;
pub mod trap;

/// Entry of the boot CPU.
pub fn main(boot: &'static BootInfo) -> ! {
    println!("Jerboa kernel {} ({})", env!("CARGO_PKG_VERSION"), ARCH);
    println!("cmdline: {:?}", boot.cmdline);
    for r in boot.ram.as_slice() {
        println!("ram: {:#x}..{:#x}", r.start, r.end);
    }
    mm::frames::init(boot);
    let v: alloc::vec::Vec<u64> = (0..1000).collect();
    println!("heap ok: sum {}", v.iter().sum::<u64>());
    println!("cpus online: {}", cpu::start_secondaries());
    power::exit(0)
}

/// Entry of every other CPU.
pub fn secondary_main() -> ! {
    println!("cpu {} up", cpu::id());
    power::halt()
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    cpu::irq_disable();
    power::stop_other_cpus();
    jk_hal::console::print_unlocked(format_args!("\nKERNEL PANIC on cpu {}: {}\n", cpu::id(), info));
    jk_hal::backtrace(|addr| jk_hal::console::print_unlocked(format_args!("  at {addr:#x}\n")));
    power::exit(134)
}

#[cfg(target_arch = "aarch64")]
const ARCH: &str = "aarch64";
#[cfg(target_arch = "x86_64")]
const ARCH: &str = "x86_64";
