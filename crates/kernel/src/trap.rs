//! What the hardware layer calls on traps and interrupts.

use jk_hal::upcall::Fault;
use jk_hal::{TrapFrame, cpu};

use crate::mm::space::FaultError;
use crate::signal::{self, SigInfo};
use crate::{klog, report, sched, syscall};

/// A system call from the application.
pub fn syscall(frame: &mut TrapFrame) {
    syscall::dispatch(frame);
}

/// A fault in the application: a page to map, or a signal for the program.
pub fn user_fault(frame: &mut TrapFrame, fault: Fault) {
    let Some(process) = sched::current_process() else {
        panic!("user fault {fault:?} without a process");
    };
    let info = match fault {
        Fault::Page { addr, write, exec } => match process.space.handle_fault(addr, write, exec) {
            Ok(()) => return,
            Err(FaultError::OutOfMemory) => {
                // No handler can run without memory either.
                report!(
                    crate::log::ERR,
                    "{} (pid {}): out of memory at {addr:#x}",
                    process.name,
                    process.pid
                );
                process.kill_by(signal::SIGKILL);
                return;
            }
            Err(FaultError::Unmapped) => SigInfo::fault(signal::SIGSEGV, signal::SEGV_MAPERR, addr),
            Err(FaultError::Denied) => SigInfo::fault(signal::SIGSEGV, signal::SEGV_ACCERR, addr),
            // The page is a file's and cannot be had.
            Err(FaultError::Io | FaultError::Later) => {
                SigInfo::fault(signal::SIGBUS, signal::BUS_ADRERR, addr)
            }
        },
        Fault::IllegalInstruction => SigInfo::fault(signal::SIGILL, 1, frame.pc()),
        Fault::Breakpoint => SigInfo::fault(signal::SIGTRAP, 1, frame.pc()),
        Fault::Alignment => SigInfo::fault(signal::SIGBUS, 1, frame.pc()),
        Fault::Arithmetic | Fault::FloatingPoint => SigInfo::fault(signal::SIGFPE, 1, frame.pc()),
        Fault::Protection => SigInfo::fault(signal::SIGSEGV, signal::SI_KERNEL, 0),
    };
    if !signal::force(info) {
        // Nothing in the program handles it: say what happened and where,
        // as a core dump would.
        klog!(
            "{} (pid {}): fatal {fault:x?} at pc {:#x}, sp {:#x}",
            process.name,
            process.pid,
            frame.pc(),
            frame.sp()
        );
        process.space.dump();
    }
}

/// A fault in the kernel on a user address: the kernel touching application
/// memory that is not mapped yet. Whatever the kernel was doing may hold a
/// lock, so a page that has to be read from a file is not waited for here:
/// the copy fails, and `uaccess` brings the page and copies again.
pub fn kernel_page_fault(addr: usize, write: bool) -> bool {
    sched::current_process().is_some_and(|p| p.space.handle_fault_now(addr, write, false).is_ok())
}

/// Work to do before returning to the application. Called with interrupts
/// off; returns with interrupts off.
pub fn user_return(frame: &mut TrapFrame) {
    loop {
        let me = sched::current();
        if let Some(process) = &me.process {
            if process.exiting() || me.user.exiting() {
                drop(me);
                cpu::irq_enable();
                crate::process::exit_current_thread();
            }
            if me.user.signal_pending() {
                cpu::irq_enable();
                signal::deliver(frame);
                cpu::irq_disable();
                continue;
            }
            // Interrupted, but whatever did it needs nothing from this
            // thread after all: the call runs again.
            if let Some((nr, arg0, _)) = me.user.take_restart() {
                frame.restart_syscall(nr, arg0);
            }
        }
        drop(me);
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
    crate::dev::interrupt(irq);
}
