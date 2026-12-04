//! What the hardware layer calls on traps and interrupts.

use jk_hal::upcall::Fault;
use jk_hal::{TrapFrame, cpu};

use crate::{klog, sched, syscall};

/// A system call from the application.
pub fn syscall(frame: &mut TrapFrame) {
    syscall::dispatch(frame);
}

/// A fault in the application: a page to map, or the end of the program.
pub fn user_fault(frame: &mut TrapFrame, fault: Fault) {
    let Some(process) = sched::current_process() else {
        panic!("user fault {fault:?} without a process");
    };
    // Signal numbers, for the exit status a shell would show (128 + signal).
    let signal = match fault {
        Fault::Page { addr, write, exec } => match process.space.handle_fault(addr, write, exec) {
            Ok(()) => return,
            Err(e) => {
                klog!("{} (pid {}): page fault not resolved: {e:?}", process.name, process.pid);
                if e == crate::mm::space::FaultError::OutOfMemory { 9 } else { 11 }
            }
        },
        Fault::IllegalInstruction => 4,
        Fault::Breakpoint => 5,
        Fault::Alignment => 7,
        Fault::Arithmetic | Fault::FloatingPoint => 8,
        Fault::Protection => 11,
    };
    klog!("{} (pid {}): fatal {fault:x?} at pc {:#x}, sp {:#x}", process.name, process.pid, frame.pc(), frame.sp());
    process.space.dump();
    process.begin_exit(128 + signal);
}

/// A fault in the kernel on a user address: the kernel touching application
/// memory that is not mapped yet.
pub fn kernel_page_fault(addr: usize, write: bool) -> bool {
    sched::current_process().is_some_and(|p| p.space.handle_fault(addr, write, false).is_ok())
}

/// Work to do before returning to the application. Called with interrupts
/// off; returns with interrupts off.
pub fn user_return(_frame: &mut TrapFrame) {
    loop {
        if sched::current_process().is_some_and(|p| p.exiting()) {
            cpu::irq_enable();
            crate::exit_thread();
        }
        if !cpu::take_resched() {
            return;
        }
        cpu::irq_enable();
        sched::schedule();
        cpu::irq_disable();
    }
}

/// The CPU's timer fired.
pub fn timer() {
    sched::timer_tick();
}

/// A device interrupt.
pub fn irq(irq: u32) {
    klog!("unexpected interrupt {irq}");
}
