//! The bootable image of the Jerboa kernel.
//!
//! The hardware layer (`jk-hal`) cannot depend on the kernel (`jk-kernel`),
//! so it calls it through symbols resolved at link time. This file defines
//! those symbols and nothing else. It is part of the audited base only
//! because exporting a symbol by name is an `unsafe` attribute.
#![no_std]
#![no_main]

use jk_hal::TrapFrame;
use jk_hal::addr::PhysAddr;
use jk_hal::boot::BootInfo;
use jk_hal::upcall::Fault;

#[unsafe(no_mangle)]
fn jk_main(boot: &'static BootInfo) -> ! {
    jk_kernel::main(boot)
}

#[unsafe(no_mangle)]
fn jk_secondary_main() -> ! {
    jk_kernel::secondary_main()
}

#[unsafe(no_mangle)]
fn jk_syscall(frame: &mut TrapFrame) {
    jk_kernel::trap::syscall(frame)
}

#[unsafe(no_mangle)]
fn jk_user_fault(frame: &mut TrapFrame, fault: Fault) {
    jk_kernel::trap::user_fault(frame, fault)
}

#[unsafe(no_mangle)]
fn jk_kernel_page_fault(addr: usize, write: bool) -> bool {
    jk_kernel::trap::kernel_page_fault(addr, write)
}

#[unsafe(no_mangle)]
fn jk_user_return(frame: &mut TrapFrame) {
    jk_kernel::trap::user_return(frame)
}

#[cfg(target_family = "wasm")]
#[unsafe(no_mangle)]
fn jk_program_call(number: usize, args: &[u64]) -> i64 {
    jk_kernel::wasi::call(number, args)
}

#[cfg(target_family = "wasm")]
#[unsafe(no_mangle)]
fn jk_program_return() {
    jk_kernel::wasi::before_return()
}

#[unsafe(no_mangle)]
fn jk_timer() {
    jk_kernel::trap::timer()
}

#[unsafe(no_mangle)]
fn jk_irq(irq: u32) {
    jk_kernel::trap::irq(irq)
}

#[unsafe(no_mangle)]
fn jk_frame_alloc(order: usize) -> Option<PhysAddr> {
    jk_kernel::mm::frames::alloc(order)
}

#[unsafe(no_mangle)]
fn jk_frame_free(addr: PhysAddr, order: usize) {
    jk_kernel::mm::frames::free(addr, order)
}

#[unsafe(no_mangle)]
fn jk_dump_state() {
    jk_kernel::debug::dump_state()
}
