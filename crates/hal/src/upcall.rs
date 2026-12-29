//! What the hardware layer calls in the kernel.
//!
//! The hardware layer cannot depend on the kernel crate, so these functions
//! are resolved at link time. The image crate defines each of them and
//! forwards to the kernel.

use crate::TrapFrame;
use crate::addr::PhysAddr;
use crate::boot::BootInfo;

/// Why the CPU trapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// A memory access the page tables do not allow.
    Page {
        /// The address accessed.
        addr: usize,
        /// The access was a write.
        write: bool,
        /// The access was an instruction fetch.
        exec: bool,
    },
    /// An instruction the CPU does not know or user mode may not run.
    IllegalInstruction,
    /// Integer division by zero or overflow.
    Arithmetic,
    /// A breakpoint instruction.
    Breakpoint,
    /// A floating point exception.
    FloatingPoint,
    /// A misaligned access or stack pointer.
    Alignment,
    /// An access outside what the mode may touch (x86 #GP and similar).
    Protection,
}

unsafe extern "Rust" {
    /// Entry of the boot CPU, on the boot stack, interrupts off.
    pub safe fn jk_main(boot: &'static BootInfo) -> !;
    /// Entry of every other CPU, on its own idle stack, interrupts off.
    pub safe fn jk_secondary_main() -> !;
    /// A system call from user mode. Interrupts are on.
    pub safe fn jk_syscall(frame: &mut TrapFrame);
    /// A fault taken in user mode. Interrupts are on.
    pub safe fn jk_user_fault(frame: &mut TrapFrame, fault: Fault);
    /// A page fault taken in kernel mode while touching user memory. Returns
    /// whether the access can be retried.
    pub safe fn jk_kernel_page_fault(addr: usize, write: bool) -> bool;
    /// Called with interrupts off before every return to user mode; returns
    /// with interrupts off once there is nothing left to do (reschedule,
    /// deliver a signal).
    pub safe fn jk_user_return(frame: &mut TrapFrame);
    /// A call of a WebAssembly program: the function's number (see
    /// `program`) and its arguments. Interrupts are on.
    #[cfg(target_family = "wasm")]
    pub safe fn jk_program_call(number: usize, args: &[u64]) -> i64;
    /// Called with interrupts on now and then before a return to such a
    /// program: as [`jk_user_return`].
    #[cfg(target_family = "wasm")]
    pub safe fn jk_program_return();
    /// The timer of this CPU fired. Interrupts are off.
    pub safe fn jk_timer();
    /// A device interrupt. Interrupts are off.
    pub safe fn jk_irq(irq: u32);
    /// Allocates `2^order` zeroed frames.
    pub safe fn jk_frame_alloc(order: usize) -> Option<PhysAddr>;
    /// Frees frames allocated with [`jk_frame_alloc`].
    pub safe fn jk_frame_free(addr: PhysAddr, order: usize);
    /// The hardware layer hit a state it cannot continue from.
    pub safe fn jk_dump_state();
}
