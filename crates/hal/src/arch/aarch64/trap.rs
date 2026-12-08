//! Exception handling on ARM64.

use core::arch::asm;
use core::fmt;

use super::gic;
use crate::addr::USER_END;
use crate::upcall::{self, Fault};
use crate::{cpu, thread};

/// The registers of an interrupted context, as the vector code saves them.
#[repr(C)]
#[derive(Clone)]
pub struct TrapFrame {
    x: [u64; 31],
    sp: u64,
    pc: u64,
    pstate: u64,
}

impl TrapFrame {
    /// The registers a thread enters user mode with for the first time.
    pub fn new_user(entry: usize, sp: usize) -> Self {
        // PSTATE 0: EL0, interrupts on.
        Self {
            x: [0; 31],
            sp: sp as u64,
            pc: entry as u64,
            pstate: 0,
        }
    }

    /// The system call number.
    pub fn syscall_number(&self) -> usize {
        self.x[8] as usize
    }

    /// The six system call arguments.
    pub fn syscall_args(&self) -> [usize; 6] {
        core::array::from_fn(|i| self.x[i] as usize)
    }

    /// Sets what the system call returns.
    pub fn set_return(&mut self, value: usize) {
        self.x[0] = value as u64;
    }

    /// The user program counter.
    pub fn pc(&self) -> usize {
        self.pc as usize
    }

    /// Sets a general register; 31 is the zero register, and writing it
    /// does nothing.
    pub(crate) fn set_x(&mut self, reg: usize, value: u64) {
        if let Some(x) = self.x.get_mut(reg) {
            *x = value;
        }
    }

    /// Sets the user program counter.
    pub fn set_pc(&mut self, pc: usize) {
        self.pc = pc as u64;
    }

    /// The user stack pointer.
    pub fn sp(&self) -> usize {
        self.sp as usize
    }

    /// Sets the user stack pointer.
    pub fn set_sp(&mut self, sp: usize) {
        self.sp = sp as u64;
    }

    /// Sets function argument `index` (0 to 5), for entering a handler.
    pub fn set_arg(&mut self, index: usize, value: usize) {
        self.x[index] = value as u64;
    }

    /// Sets the register a function returns to (`x30`).
    pub fn set_link(&mut self, value: usize) {
        self.x[30] = value as u64;
    }

    /// Sets the frame pointer (`x29`).
    pub fn set_frame_pointer(&mut self, value: usize) {
        self.x[29] = value as u64;
    }

    /// The general registers in the order of Linux's `sigcontext`:
    /// `x0`..`x30`, `sp`, `pc`, `pstate`.
    pub fn export(&self) -> [u64; Self::REGS] {
        let mut out = [0; Self::REGS];
        out[..31].copy_from_slice(&self.x);
        out[31] = self.sp;
        out[32] = self.pc;
        out[33] = self.pstate;
        out
    }

    /// Loads registers given by the application (`rt_sigreturn`). Only the
    /// condition flags of `pstate` are taken: the frame still returns to
    /// user mode with interrupts on.
    pub fn import(&mut self, regs: &[u64; Self::REGS]) {
        self.x.copy_from_slice(&regs[..31]);
        self.sp = regs[31];
        self.pc = regs[32];
        self.pstate = regs[33] & PSTATE_USER;
    }

    /// Number of values in [`TrapFrame::export`].
    pub const REGS: usize = 34;

    /// Makes the interrupted system call run again when the frame returns:
    /// `arg0` is the first argument it was made with. (`_nr` is still in
    /// `x8`.)
    pub fn restart_syscall(&mut self, _nr: usize, arg0: usize) {
        self.x[0] = arg0 as u64;
        self.pc -= 4;
    }
}

/// The bits of PSTATE user mode owns: the condition flags N, Z, C and V.
const PSTATE_USER: u64 = 0xf000_0000;

impl fmt::Display for TrapFrame {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        writeln!(
            f,
            "  pc  {:016x}  sp  {:016x}  pstate {:08x}",
            self.pc, self.sp, self.pstate
        )?;
        for (i, pair) in self.x.chunks(4).enumerate() {
            write!(f, " ")?;
            for (j, v) in pair.iter().enumerate() {
                write!(f, " x{:<2} {:016x}", i * 4 + j, v)?;
            }
            writeln!(f)?;
        }
        Ok(())
    }
}

unsafe extern "C" {
    // The routine itself is declared as a function elsewhere: one symbol
    // must not have two types, so its range starts at a label of its own.
    static jk_copy_user_start: u8;
    static jk_copy_user_end: u8;
    static jk_copy_user_fixup: u8;
}

fn syndrome() -> (u64, usize) {
    let (esr, far): (u64, usize);
    // SAFETY: reading the fault syndrome registers.
    unsafe {
        asm!("mrs {}, esr_el1", "mrs {}, far_el1", out(reg) esr, out(reg) far, options(nomem, nostack, preserves_flags));
    }
    (esr, far)
}

/// Decodes a data or instruction abort into a fault.
fn abort_fault(esr: u64, far: usize, exec: bool) -> Fault {
    match esr & 0x3f {
        // Translation, access flag and permission faults, levels 0 to 3.
        0x04..=0x0f => Fault::Page {
            addr: far,
            write: !exec && esr & (1 << 6) != 0,
            exec,
        },
        0x21 => Fault::Alignment,
        _ => Fault::Protection,
    }
}

/// `pc`: where the CPU was, for whoever samples it.
fn handle_interrupts(pc: usize) {
    while let Some((intid, token)) = gic::acknowledge() {
        match intid {
            gic::PPI_TIMER => {
                // The timer line is level triggered: silence it before the
                // end of interrupt, or it fires again at once.
                super::set_timer(None);
                gic::end(token);
                crate::time::timer_fired();
                crate::cpu::this().interrupted.set(pc);
                upcall::jk_timer();
            }
            gic::SGI_RESCHED => gic::end(token),
            gic::SGI_STOP => {
                gic::end(token);
                super::halt();
            }
            _ => {
                upcall::jk_irq(intid);
                gic::end(token);
            }
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn jk_hal_el0_sync(frame: &mut TrapFrame) {
    let (esr, far) = syndrome();
    cpu::irq_enable();
    match esr >> 26 {
        0x15 => upcall::jk_syscall(frame),
        0x18 if super::idregs::emulate(frame, esr) => {}
        0x00 if super::idregs::emulate_undefined(frame) => {}
        0x20 => upcall::jk_user_fault(frame, abort_fault(esr, far, true)),
        0x24 => upcall::jk_user_fault(frame, abort_fault(esr, far, false)),
        0x22 | 0x26 => upcall::jk_user_fault(frame, Fault::Alignment),
        0x2c => upcall::jk_user_fault(frame, Fault::FloatingPoint),
        0x30 | 0x32 | 0x34 | 0x3c => upcall::jk_user_fault(frame, Fault::Breakpoint),
        ec => {
            // Every class not decoded above ends here, class 0 (an
            // instruction the CPU does not know) included: say which, or
            // any fault the kernel does not decode reads the same.
            crate::println!(
                "jk: exception class {ec:#x} from user mode (ESR {esr:#x}, FAR {far:#x})"
            );
            upcall::jk_user_fault(frame, Fault::IllegalInstruction)
        }
    }
    cpu::irq_disable();
    thread::before_user_return(frame);
    // Whatever the kernel wrote into the frame, it returns to EL0.
    frame.pstate &= PSTATE_USER;
}

#[unsafe(no_mangle)]
extern "C" fn jk_hal_el0_irq(frame: &mut TrapFrame) {
    handle_interrupts(frame.pc());
    thread::before_user_return(frame);
    frame.pstate &= PSTATE_USER;
}

#[unsafe(no_mangle)]
extern "C" fn jk_hal_el1_irq(frame: &mut TrapFrame) {
    handle_interrupts(frame.pc());
}

#[unsafe(no_mangle)]
extern "C" fn jk_hal_el1_sync(frame: &mut TrapFrame) {
    let (esr, far) = syndrome();
    // A data abort in the kernel on a user address is the kernel reading or
    // writing application memory that is not there yet.
    if esr >> 26 == 0x25 && far < USER_END {
        if let Fault::Page { addr, write, .. } = abort_fault(esr, far, false) {
            let irqs_were_on = frame.pstate & (1 << 7) == 0;
            if irqs_were_on {
                cpu::irq_enable();
            }
            let resolved = upcall::jk_kernel_page_fault(addr, write);
            cpu::irq_disable();
            if resolved {
                return;
            }
        }
        let pc = frame.pc as usize;
        if (&raw const jk_copy_user_start as usize..&raw const jk_copy_user_end as usize)
            .contains(&pc)
        {
            frame.pc = &raw const jk_copy_user_fixup as u64;
            return;
        }
    }
    panic!("kernel fault: esr {esr:#x} far {far:#x}\n{frame}");
}

#[unsafe(no_mangle)]
extern "C" fn jk_hal_bad_trap(frame: &mut TrapFrame) -> ! {
    let (esr, far) = syndrome();
    panic!("unexpected exception: esr {esr:#x} far {far:#x}\n{frame}");
}

#[unsafe(no_mangle)]
extern "C" fn jk_hal_stack_overflow(pc: usize, far: usize) -> ! {
    panic!("kernel stack overflow at pc {pc:#x} (fault address {far:#x})");
}
