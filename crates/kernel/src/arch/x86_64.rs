//! x86_64: names, capabilities and the signal frame.

use jk_core::abi::syscalls::Arch;

pub const NAME: &str = "x86_64";
pub const ARCH: Arch = Arch::X86_64;
/// `AT_HWCAP` on x86_64 is CPUID.1:EDX; programs read CPUID themselves,
/// so the baseline every x86_64 CPU has is enough.
pub const HWCAP: usize = 0x178b_fbff;

pub mod signal {
    //! Linux's `rt_sigframe` on x86_64:
    //!
    //! ```text
    //!   0  return address (the handler's restorer)
    //!   8  ucontext: flags, link, stack (24), sigcontext (256), mask
    //! 312  siginfo (128)
    //! 440
    //! ```
    //!
    //! The extended registers are saved above it, 64-byte aligned, in the
    //! XSAVE format with the two markers Linux adds so that a program can
    //! tell how much is there.

    use alloc::vec;

    use jk_core::abi::errno::Errno;
    use jk_hal::TrapFrame;
    use jk_hal::thread::FpState;

    use crate::signal::{AltStack, SA_ONSTACK, SA_RESTORER, SS_DISABLE, SigAction, SigInfo};
    use crate::uaccess::{self, get_u32, get_u64, put_u32, put_u64};

    /// `mov eax, 15 (rt_sigreturn); syscall`.
    pub const SIGRETURN_CODE: &[u8] = &[0xb8, 0x0f, 0x00, 0x00, 0x00, 0x0f, 0x05];

    const FRAME: usize = 440;
    const UC: usize = 8;
    const UC_STACK: usize = UC + 16;
    const UC_REGS: usize = UC + 40;
    const UC_SEGMENTS: usize = UC_REGS + 144;
    const UC_ERR: usize = UC_REGS + 152;
    const UC_TRAPNO: usize = UC_REGS + 160;
    const UC_OLDMASK: usize = UC_REGS + 168;
    const UC_CR2: usize = UC_REGS + 176;
    const UC_FPSTATE: usize = UC_REGS + 184;
    const UC_MASK: usize = UC + 296;
    const INFO: usize = 312;
    /// Below the stack pointer, the 128 bytes a function may use without
    /// moving it.
    const RED_ZONE: usize = 128;

    const UC_FP_XSTATE: u64 = 1;
    const FP_XSTATE_MAGIC1: u32 = 0x4650_5853;
    const FP_XSTATE_MAGIC2: u32 = 0x4650_5845;
    /// Offset of the software-reserved words in the FXSAVE area.
    const SW_RESERVED: usize = 464;

    /// Index of `rsp`, `rip` and `eflags` in the exported registers.
    const RSP: usize = 15;

    pub fn push_frame(
        frame: &mut TrapFrame,
        action: &SigAction,
        info: &SigInfo,
        mask: u64,
        altstack: &AltStack,
        _trampoline: usize,
    ) -> Result<(), Errno> {
        // Without a restorer the handler would return to address zero; every
        // C library supplies one, and Linux requires it here too.
        if action.flags & SA_RESTORER == 0 {
            return Err(Errno::EFAULT);
        }
        let regs = frame.export();
        let sp = regs[RSP] as usize;
        let top = if action.flags & SA_ONSTACK != 0 && !altstack.disabled && !altstack.contains(sp)
        {
            altstack.sp + altstack.size
        } else {
            sp.checked_sub(RED_ZONE).ok_or(Errno::EFAULT)?
        };

        let fp_len = FpState::image_len();
        let extended = fp_len > 512;
        let fp_total = fp_len + if extended { 4 } else { 0 };
        let fp_addr = top.checked_sub(fp_total).ok_or(Errno::EFAULT)? & !63;
        // The handler starts as if called: the stack is 16-byte aligned
        // before the return address was pushed.
        let frame_addr = ((fp_addr.checked_sub(FRAME).ok_or(Errno::EFAULT)?) & !15) - 8;

        let mut fp = vec![0u8; fp_total];
        FpState::capture().write_to(&mut fp);
        if extended {
            let features = get_u64(&fp, 512);
            put_u32(&mut fp, SW_RESERVED, FP_XSTATE_MAGIC1);
            put_u32(&mut fp, SW_RESERVED + 4, fp_total as u32);
            put_u64(&mut fp, SW_RESERVED + 8, features);
            put_u32(&mut fp, SW_RESERVED + 16, fp_len as u32);
            put_u32(&mut fp, fp_len, FP_XSTATE_MAGIC2);
        }
        uaccess::write(fp_addr, &fp)?;

        let mut out = [0u8; FRAME];
        put_u64(&mut out, 0, action.restorer as u64);
        put_u64(&mut out, UC, if extended { UC_FP_XSTATE } else { 0 });
        put_u64(&mut out, UC_STACK, altstack.sp as u64);
        put_u32(&mut out, UC_STACK + 8, altstack.flags(sp));
        put_u64(&mut out, UC_STACK + 16, altstack.size as u64);
        for (i, reg) in regs.iter().enumerate() {
            put_u64(&mut out, UC_REGS + i * 8, *reg);
        }
        // cs, gs, fs, ss: the selectors user code runs with.
        out[UC_SEGMENTS..UC_SEGMENTS + 8].copy_from_slice(&[0x23, 0, 0, 0, 0, 0, 0x1b, 0]);
        let (error, vector) = frame.fault_info();
        put_u64(&mut out, UC_ERR, error);
        put_u64(&mut out, UC_TRAPNO, vector);
        put_u64(&mut out, UC_OLDMASK, mask);
        put_u64(
            &mut out,
            UC_CR2,
            if info.signo == crate::signal::SIGSEGV {
                info.fields[0]
            } else {
                0
            },
        );
        put_u64(&mut out, UC_FPSTATE, fp_addr as u64);
        put_u64(&mut out, UC_MASK, mask);
        out[INFO..].copy_from_slice(&info.to_bytes());
        uaccess::write(frame_addr, &out)?;

        let mut regs = regs;
        regs[RSP] = frame_addr as u64;
        regs[16] = action.handler as u64; // rip
        regs[17] &= !0x0001_0500; // clear the direction, trap and resume flags
        regs[8] = u64::from(info.signo); // rdi
        regs[9] = (frame_addr + INFO) as u64; // rsi
        regs[12] = (frame_addr + UC) as u64; // rdx
        regs[13] = 0; // rax: no vector registers used for a variadic call
        frame.import(&regs);
        Ok(())
    }

    /// Restores the registers a frame saved. Returns the signal mask and
    /// the alternate stack to go back to.
    pub fn pop_frame(frame: &mut TrapFrame) -> Result<(u64, AltStack), Errno> {
        // The handler's `ret` consumed the return address: the stack
        // pointer is at the ucontext.
        let base = frame.sp().checked_sub(UC).ok_or(Errno::EFAULT)?;
        let saved = uaccess::read::<FRAME>(base)?;
        let mut regs = [0u64; TrapFrame::REGS];
        for (i, reg) in regs.iter_mut().enumerate() {
            *reg = get_u64(&saved, UC_REGS + i * 8);
        }
        let fp_addr = get_u64(&saved, UC_FPSTATE) as usize;
        if fp_addr != 0 {
            let mut fp = vec![0u8; FpState::image_len()];
            jk_hal::user::copy_in(&mut fp, fp_addr).map_err(|_| Errno::EFAULT)?;
            FpState::from_bytes(&fp).ok_or(Errno::EFAULT)?.install();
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
