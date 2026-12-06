//! ARM64: names, capabilities and the signal frame.

use jk_core::abi::syscalls::Arch;

pub const NAME: &str = "aarch64";
pub const ARCH: Arch = Arch::Aarch64;
/// `AT_HWCAP` and `AT_HWCAP2`: what the CPU's identification registers
/// say, as a program that reads them is told.
/// Read once: each identification register is a trap to the hypervisor.
pub fn hwcaps() -> (usize, usize) {
    static HWCAPS: jk_hal::sync::Once<(usize, usize)> = jk_hal::sync::Once::new();
    *HWCAPS.call_once(jk_hal::cpu::user_hwcaps)
}

pub mod signal {
    //! Linux's `rt_sigframe` on ARM64:
    //!
    //! ```text
    //!    0  siginfo (128)
    //!  128  ucontext: flags, link, stack (24), mask, padding to 304
    //!  304  fault address, x0..x30, sp, pc, pstate
    //!  592  records: the FPSIMD state, then an empty one; 4096 bytes
    //! 4688  frame record: the interrupted x29 and x30
    //! ```

    use jk_core::abi::errno::Errno;
    use jk_hal::TrapFrame;
    use jk_hal::thread::FpState;

    use crate::signal::{AltStack, SA_ONSTACK, SA_RESTORER, SS_DISABLE, SigAction, SigInfo};
    use crate::uaccess::{self, get_u32, get_u64, put_u32, put_u64};

    const FRAME: usize = 4688;
    const UC_STACK: usize = 144;
    const UC_MASK: usize = 168;
    const FAULT_ADDRESS: usize = 304;
    const REGS: usize = 312;
    const RECORDS: usize = 592;
    const FPSIMD_MAGIC: u32 = 0x4650_8001;
    const FPSIMD_SIZE: usize = 528;

    const SP: usize = 31;
    const PC: usize = 32;

    pub fn push_frame(
        frame: &mut TrapFrame,
        action: &SigAction,
        info: &SigInfo,
        mask: u64,
        altstack: &AltStack,
        trampoline: usize,
    ) -> Result<(), Errno> {
        let regs = frame.export();
        let sp = regs[SP] as usize;
        let top = if action.flags & SA_ONSTACK != 0 && !altstack.disabled && !altstack.contains(sp)
        {
            altstack.sp + altstack.size
        } else {
            sp
        };
        let record = top.checked_sub(16).ok_or(Errno::EFAULT)? & !15;
        let frame_addr = record.checked_sub(FRAME).ok_or(Errno::EFAULT)?;
        let restorer = if action.flags & SA_RESTORER != 0 {
            action.restorer
        } else {
            trampoline
        };
        if restorer == 0 {
            return Err(Errno::EFAULT);
        }

        // Too large for the kernel stack in one piece: the frame is built
        // on the heap.
        let mut out = alloc::vec![0u8; FRAME + 16];
        out[..128].copy_from_slice(&info.to_bytes());
        put_u64(&mut out, UC_STACK, altstack.sp as u64);
        put_u32(&mut out, UC_STACK + 8, altstack.flags(sp));
        put_u64(&mut out, UC_STACK + 16, altstack.size as u64);
        put_u64(&mut out, UC_MASK, mask);
        let faulting = matches!(info.signo, crate::signal::SIGSEGV | crate::signal::SIGBUS);
        put_u64(
            &mut out,
            FAULT_ADDRESS,
            if faulting { info.fields[0] } else { 0 },
        );
        for (i, reg) in regs.iter().enumerate() {
            put_u64(&mut out, REGS + i * 8, *reg);
        }
        put_u32(&mut out, RECORDS, FPSIMD_MAGIC);
        put_u32(&mut out, RECORDS + 4, FPSIMD_SIZE as u32);
        FpState::capture().write_to(&mut out[RECORDS + 8..RECORDS + FPSIMD_SIZE]);
        // The record after it is all zeroes: the end of the list.
        put_u64(&mut out, FRAME, regs[29]);
        put_u64(&mut out, FRAME + 8, regs[30]);
        uaccess::write(frame_addr, &out)?;

        let mut regs = regs;
        regs[0] = u64::from(info.signo);
        regs[1] = frame_addr as u64;
        regs[2] = (frame_addr + 128) as u64;
        regs[29] = record as u64;
        regs[30] = restorer as u64;
        regs[SP] = frame_addr as u64;
        regs[PC] = action.handler as u64;
        frame.import(&regs);
        Ok(())
    }

    /// Restores the registers a frame saved. Returns the signal mask and
    /// the alternate stack to go back to.
    pub fn pop_frame(frame: &mut TrapFrame) -> Result<(u64, AltStack), Errno> {
        let base = frame.sp();
        let mut saved = alloc::vec![0u8; FRAME];
        jk_hal::user::copy_in(&mut saved, base).map_err(|_| Errno::EFAULT)?;
        let mut regs = [0u64; TrapFrame::REGS];
        for (i, reg) in regs.iter_mut().enumerate() {
            *reg = get_u64(&saved, REGS + i * 8);
        }
        // Walk the records for the floating-point state. A handler may
        // have rewritten them: every size is checked against the area.
        let mut at = RECORDS;
        while at + 8 <= FRAME {
            let (magic, size) = (get_u32(&saved, at), get_u32(&saved, at + 4) as usize);
            if magic == 0 || size < 8 || at + size > FRAME {
                break;
            }
            if magic == FPSIMD_MAGIC && size >= FPSIMD_SIZE {
                FpState::from_bytes(&saved[at + 8..at + FPSIMD_SIZE])
                    .ok_or(Errno::EFAULT)?
                    .install();
            }
            at += size;
        }
        frame.import(&regs);
        let altstack = AltStack {
            sp: get_u64(&saved, UC_STACK) as usize,
            size: get_u64(&saved, UC_STACK + 16) as usize,
            disabled: get_u32(&saved, UC_STACK + 8) & SS_DISABLE != 0,
        };
        Ok((get_u64(&saved, UC_MASK), altstack))
    }
}
