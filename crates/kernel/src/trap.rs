//! What the hardware layer calls on traps and interrupts.

use jk_hal::TrapFrame;
use jk_hal::upcall::Fault;

/// A system call from the application.
pub fn syscall(_frame: &mut TrapFrame) {}

/// A fault in the application.
pub fn user_fault(_frame: &mut TrapFrame, _fault: Fault) {}

/// A fault in the kernel on a user address.
pub fn kernel_page_fault(_addr: usize, _write: bool) -> bool {
    false
}

/// Work to do before returning to the application.
pub fn user_return(_frame: &mut TrapFrame) {}

/// The CPU's timer fired.
pub fn timer() {}

/// A device interrupt.
pub fn irq(_irq: u32) {}
