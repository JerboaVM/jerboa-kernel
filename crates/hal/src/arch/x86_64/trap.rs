//! Trap handling on x86_64.

use core::arch::asm;
use core::fmt;

use super::apic;
use crate::addr::USER_END;
use crate::upcall::{self, Fault};
use crate::{cpu, thread};

const USER_CS: u64 = 0x23;
const USER_SS: u64 = 0x1b;
/// Flags user mode may set: status and control flags, no IOPL, no interrupt
/// masking.
const USER_FLAGS: u64 = 0x0000_0000_0024_0dd5;

/// The registers of an interrupted context, as the entry code saves them.
#[repr(C)]
#[derive(Clone)]
pub struct TrapFrame {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    rbp: u64,
    rbx: u64,
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rax: u64,
    rcx: u64,
    rdx: u64,
    rsi: u64,
    rdi: u64,
    vector: u64,
    error: u64,
    rip: u64,
    cs: u64,
    rflags: u64,
    rsp: u64,
    ss: u64,
}

impl TrapFrame {
    /// The registers a thread enters user mode with for the first time.
    pub fn new_user(entry: usize, sp: usize) -> Self {
        Self {
            r15: 0,
            r14: 0,
            r13: 0,
            r12: 0,
            rbp: 0,
            rbx: 0,
            r11: 0,
            r10: 0,
            r9: 0,
            r8: 0,
            rax: 0,
            rcx: 0,
            rdx: 0,
            rsi: 0,
            rdi: 0,
            vector: 0,
            error: 0,
            rip: entry as u64,
            cs: USER_CS,
            rflags: 0x202,
            rsp: sp as u64,
            ss: USER_SS,
        }
    }

    /// The system call number.
    pub fn syscall_number(&self) -> usize {
        self.rax as usize
    }

    /// The six system call arguments.
    pub fn syscall_args(&self) -> [usize; 6] {
        [self.rdi, self.rsi, self.rdx, self.r10, self.r8, self.r9].map(|v| v as usize)
    }

    /// Sets what the system call returns.
    pub fn set_return(&mut self, value: usize) {
        self.rax = value as u64;
    }

    /// The user program counter.
    pub fn pc(&self) -> usize {
        self.rip as usize
    }

    /// Sets the user program counter.
    pub fn set_pc(&mut self, pc: usize) {
        self.rip = pc as u64;
    }

    /// The user stack pointer.
    pub fn sp(&self) -> usize {
        self.rsp as usize
    }

    /// Sets the user stack pointer.
    pub fn set_sp(&mut self, sp: usize) {
        self.rsp = sp as u64;
    }

    /// Sets function argument `index` (0 to 5), for entering a handler.
    pub fn set_arg(&mut self, index: usize, value: usize) {
        let value = value as u64;
        match index {
            0 => self.rdi = value,
            1 => self.rsi = value,
            2 => self.rdx = value,
            3 => self.rcx = value,
            4 => self.r8 = value,
            _ => self.r9 = value,
        }
    }

    /// The general registers in the order of Linux's `sigcontext`: `r8`
    /// to `r15`, `rdi`, `rsi`, `rbp`, `rbx`, `rdx`, `rax`, `rcx`, `rsp`,
    /// `rip`, `eflags`.
    pub fn export(&self) -> [u64; Self::REGS] {
        [
            self.r8,
            self.r9,
            self.r10,
            self.r11,
            self.r12,
            self.r13,
            self.r14,
            self.r15,
            self.rdi,
            self.rsi,
            self.rbp,
            self.rbx,
            self.rdx,
            self.rax,
            self.rcx,
            self.rsp,
            self.rip,
            self.rflags,
        ]
    }

    /// Loads registers given by the application (`rt_sigreturn`). The
    /// return path keeps the frame in user mode whatever the flags say.
    pub fn import(&mut self, regs: &[u64; Self::REGS]) {
        [
            self.r8,
            self.r9,
            self.r10,
            self.r11,
            self.r12,
            self.r13,
            self.r14,
            self.r15,
            self.rdi,
            self.rsi,
            self.rbp,
            self.rbx,
            self.rdx,
            self.rax,
            self.rcx,
            self.rsp,
            self.rip,
            self.rflags,
        ] = *regs;
        sanitize(self);
    }

    /// Number of values in [`TrapFrame::export`].
    pub const REGS: usize = 18;

    /// The error code and vector of the fault that produced this frame,
    /// for the `err` and `trapno` fields of a signal frame.
    pub fn fault_info(&self) -> (u64, u64) {
        (self.error, self.vector)
    }

    /// Makes the interrupted system call run again when the frame returns:
    /// `nr` is its number, which the result has replaced in `rax`. The
    /// first argument is still in `rdi`.
    pub fn restart_syscall(&mut self, nr: usize, _arg0: usize) {
        self.rax = nr as u64;
        // Both `syscall` and `int 0x80` are two bytes long.
        self.rip -= 2;
    }

    #[allow(
        clippy::wrong_self_convention,
        reason = "whether the trap came from user mode"
    )]
    fn from_user(&self) -> bool {
        self.cs & 3 != 0
    }
}

impl fmt::Display for TrapFrame {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        writeln!(
            f,
            "  rip {:016x}  rsp {:016x}  rflags {:08x}  cs {:x}  error {:x}",
            self.rip, self.rsp, self.rflags, self.cs, self.error
        )?;
        writeln!(
            f,
            "  rax {:016x}  rbx {:016x}  rcx {:016x}  rdx {:016x}",
            self.rax, self.rbx, self.rcx, self.rdx
        )?;
        writeln!(
            f,
            "  rsi {:016x}  rdi {:016x}  rbp {:016x}  r8  {:016x}",
            self.rsi, self.rdi, self.rbp, self.r8
        )?;
        writeln!(
            f,
            "  r9  {:016x}  r10 {:016x}  r11 {:016x}  r12 {:016x}",
            self.r9, self.r10, self.r11, self.r12
        )?;
        writeln!(
            f,
            "  r13 {:016x}  r14 {:016x}  r15 {:016x}",
            self.r13, self.r14, self.r15
        )
    }
}

unsafe extern "C" {
    // The routine itself is declared as a function elsewhere: one symbol
    // must not have two types, so its range starts at a label of its own.
    static jk_copy_user_start: u8;
    static jk_copy_user_end: u8;
    static jk_copy_user_fixup: u8;
}

fn fault_address() -> usize {
    let v: usize;
    // SAFETY: reading CR2.
    unsafe { asm!("mov {}, cr2", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// The fault a CPU exception means, or `None` if it is not one user code
/// can cause.
fn exception_fault(frame: &TrapFrame) -> Option<Fault> {
    Some(match frame.vector {
        0 | 4 => Fault::Arithmetic,
        1 | 3 => Fault::Breakpoint,
        6 | 7 => Fault::IllegalInstruction,
        5 | 10 | 11 | 12 | 13 => Fault::Protection,
        14 => Fault::Page {
            addr: fault_address(),
            write: frame.error & 2 != 0,
            exec: frame.error & 16 != 0,
        },
        16 | 19 => Fault::FloatingPoint,
        17 => Fault::Alignment,
        _ => return None,
    })
}

fn kernel_exception(frame: &mut TrapFrame) {
    if frame.vector == 14 {
        let addr = fault_address();
        if addr < USER_END {
            if frame.rflags & 0x200 != 0 {
                cpu::irq_enable();
            }
            let resolved = upcall::jk_kernel_page_fault(addr, frame.error & 2 != 0);
            cpu::irq_disable();
            if resolved {
                return;
            }
            let pc = frame.rip as usize;
            if (&raw const jk_copy_user_start as usize..&raw const jk_copy_user_end as usize)
                .contains(&pc)
            {
                frame.rip = &raw const jk_copy_user_fixup as u64;
                return;
            }
        }
        panic!("kernel page fault at {addr:#x}\n{frame}");
    }
    if frame.vector == 8 {
        panic!("double fault: most likely a kernel stack overflow\n{frame}");
    }
    panic!("kernel exception {}\n{frame}", frame.vector);
}

#[unsafe(no_mangle)]
extern "C" fn jk_hal_trap(frame: &mut TrapFrame) {
    let user = frame.from_user();
    match frame.vector {
        // Nothing in the machine raises an NMI but the host, which does it
        // to see what a guest that stopped making progress is doing.
        2 => panic!("NMI: the host asked for the kernel's state\n{frame}"),
        0..32 => {
            if user && let Some(fault) = exception_fault(frame) {
                cpu::irq_enable();
                upcall::jk_user_fault(frame, fault);
                cpu::irq_disable();
            } else {
                kernel_exception(frame);
            }
        }
        apic::VECTOR_TIMER => {
            apic::end_of_interrupt();
            crate::time::timer_fired();
            cpu::this().interrupted.set(frame.pc());
            upcall::jk_timer();
        }
        apic::VECTOR_RESCHED => apic::end_of_interrupt(),
        apic::VECTOR_TLB => {
            super::service_shootdown();
            apic::end_of_interrupt();
        }
        apic::VECTOR_STOP => super::halt(),
        apic::VECTOR_SPURIOUS => {}
        vector => {
            upcall::jk_irq(vector as u32);
            apic::end_of_interrupt();
        }
    }
    if user {
        thread::before_user_return(frame);
        sanitize(frame);
    }
}

/// Makes sure a frame about to be restored returns to user mode and nowhere
/// else, whatever the kernel wrote into it.
fn sanitize(frame: &mut TrapFrame) {
    frame.cs = USER_CS;
    frame.ss = USER_SS;
    frame.rflags = (frame.rflags & USER_FLAGS) | 0x202;
    // IRET to a non-canonical address faults in kernel mode. Send such a
    // frame to an address that is canonical and never mapped instead: the
    // application then takes the fault itself.
    if frame.rip >= USER_END as u64 {
        frame.rip = USER_END as u64;
    }
}

/// A system call. Returns whether the fast return (SYSRET) may be used.
#[unsafe(no_mangle)]
extern "C" fn jk_hal_syscall(frame: &mut TrapFrame) -> bool {
    let (rip, rflags) = (frame.rip, frame.rflags);
    cpu::irq_enable();
    upcall::jk_syscall(frame);
    cpu::irq_disable();
    thread::before_user_return(frame);
    sanitize(frame);
    // SYSRET takes rip from rcx and rflags from r11 and faults in kernel
    // mode on a non-canonical rip. Use it only when the frame still returns
    // to where the call came from; anything else (a signal handler, a new
    // program) goes through IRET.
    let fast = frame.rip == rip
        && frame.rflags == rflags
        && frame.rip < USER_END as u64
        && frame.rflags & 0x100 == 0;
    if fast {
        frame.rcx = frame.rip;
        frame.r11 = frame.rflags;
    }
    fast
}
