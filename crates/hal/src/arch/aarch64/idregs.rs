//! The CPU's identification registers as a program sees them.
//!
//! A program at EL0 that reads `ID_AA64ISAR0_EL1` and the like traps to
//! the kernel, which answers, as Linux has since 4.11 and says with
//! `HWCAP_CPUID`; Go's `golang.org/x/sys/cpu` reads them that way, and
//! died of `SIGILL` without it. The answer is what the hardware says,
//! less what the kernel does not turn on for programs: a feature that is
//! claimed and not enabled is an instruction that faults later.
//!
//! The same values give `AT_HWCAP` and `AT_HWCAP2`, so the two ways a
//! program asks agree.

use core::arch::asm;

use super::trap::TrapFrame;

macro_rules! mrs {
    ($reg:literal) => {{
        let v: u64;
        // SAFETY: reading an identification register at EL1 has no
        // effect but the value.
        unsafe { asm!(concat!("mrs {}, ", $reg), out(reg) v, options(nomem, nostack, preserves_flags)) };
        v
    }};
}

/// The fields of `value` at `(lowest bit, width)`, the rest zero.
fn keep(value: u64, fields: &[(u32, u32)]) -> u64 {
    fields.iter().fold(0, |out, &(lo, bits)| {
        out | (value & (((1u64 << bits) - 1) << lo))
    })
}

fn field(value: u64, lo: u32) -> u64 {
    (value >> lo) & 0xf
}

/// The register `S3_0_C0_C<crm>_<op2>` as a program is told it; zero for
/// what is not there or not told.
pub fn user_view(crm: u32, op2: u32) -> u64 {
    match (crm, op2) {
        (0, 0) => mrs!("midr_el1"),
        // As Linux: what CPU the program runs on is not its to know.
        (0, 5) => 0x8000_0000,
        // ID_AA64PFR0_EL1: EL0 and EL1 in AArch64 only, floating point,
        // Advanced SIMD, DIT, CSV2 and CSV3. Not SVE, AMU, MPAM, RAS.
        (4, 0) => {
            keep(
                mrs!("id_aa64pfr0_el1"),
                &[(16, 4), (20, 4), (48, 4), (56, 4), (60, 4)],
            ) | 0x11
        }
        // ID_AA64PFR1_EL1: SSBS. Not BTI, MTE or SME, which the kernel
        // does not set up.
        (4, 1) => keep(mrs!("id_aa64pfr1_el1"), &[(4, 4)]),
        // ID_AA64DFR0_EL1: debug architecture v8, as Linux says.
        (5, 0) => 0x6,
        // ID_AA64ISAR0_EL1: every instruction set extension, not TME
        // and not the TLB maintenance of EL1.
        (6, 0) => {
            let v = mrs!("id_aa64isar0_el1");
            v & !(0xf << 24) & !(0xf << 56)
        }
        // ID_AA64ISAR1_EL1: not pointer authentication, SPECRES, XS or
        // LS64, which need the kernel to turn them on.
        (6, 1) => keep(
            mrs!("id_aa64isar1_el1"),
            &[
                (0, 4),
                (12, 4),
                (16, 4),
                (20, 4),
                (32, 4),
                (36, 4),
                (44, 4),
                (48, 4),
                (52, 4),
            ],
        ),
        // ID_AA64ISAR2_EL1: WFxT, RPRES, BC, CLRBHB. Not MOPS, which
        // faults unless the kernel enables it.
        (6, 2) => keep(mrs!("S3_0_C0_C6_2"), &[(0, 4), (4, 4), (20, 4), (28, 4)]),
        _ => 0,
    }
}

/// Answers an EL0 read of an identification register (`MRS` trapped,
/// exception class 0x18). False when the instruction is anything else.
pub fn emulate(frame: &mut TrapFrame, esr: u64) -> bool {
    let iss = esr & 0x1ff_ffff;
    let read = iss & 1 == 1;
    let op0 = (iss >> 20) & 3;
    let op2 = ((iss >> 17) & 7) as u32;
    let op1 = (iss >> 14) & 7;
    let crn = (iss >> 10) & 0xf;
    let rt = ((iss >> 5) & 0x1f) as usize;
    let crm = ((iss >> 1) & 0xf) as u32;
    if !read || op0 != 3 || op1 != 0 || crn != 0 {
        return false;
    }
    frame.set_x(rt, user_view(crm, op2));
    frame.set_pc(frame.pc() + 4);
    true
}

/// Answers an EL0 read of an identification register that the CPU
/// reported as an undefined instruction (exception class 0x00): before
/// FEAT_IDST (ARMv8.4) that is how such a read traps, as on a Cortex-A72,
/// and Linux decodes the instruction the same way. False when the word at
/// the program counter is not such a read.
pub fn emulate_undefined(frame: &mut TrapFrame) -> bool {
    let Ok(insn) = crate::user::load_u32(frame.pc()) else {
        return false;
    };
    // MRS Xt, <system register>: 1101 0101 0011 o0 op1 CRn CRm op2 Rt.
    if insn & 0xfff0_0000 != 0xd530_0000 {
        return false;
    }
    let field = |shift: u32, width: u32| u64::from(insn >> shift & ((1 << width) - 1));
    // The same fields as the syndrome of a trapped MRS (class 0x18).
    let iss = (2 + field(19, 1)) << 20
        | field(5, 3) << 17
        | field(16, 3) << 14
        | field(12, 4) << 10
        | field(0, 5) << 5
        | field(8, 4) << 1
        | 1;
    emulate(frame, iss)
}

/// `AT_HWCAP` and `AT_HWCAP2`, from what `user_view` tells.
pub fn hwcaps() -> (usize, usize) {
    let pfr0 = user_view(4, 0);
    let pfr1 = user_view(4, 1);
    let isar0 = user_view(6, 0);
    let isar1 = user_view(6, 1);
    let mut cap = 0u64;
    let mut cap2 = 0u64;
    let mut set = |on: bool, bit: u32, two: bool| {
        if on {
            if two {
                cap2 |= 1 << bit;
            } else {
                cap |= 1 << bit;
            }
        }
    };
    let fp = field(pfr0, 16);
    let simd = field(pfr0, 20);
    set(fp != 0xf, 0, false);
    set(simd != 0xf, 1, false);
    set(field(isar0, 4) >= 1, 3, false); // AES
    set(field(isar0, 4) >= 2, 4, false); // PMULL
    set(field(isar0, 8) >= 1, 5, false); // SHA1
    set(field(isar0, 12) >= 1, 6, false); // SHA2
    set(field(isar0, 16) >= 1, 7, false); // CRC32
    set(field(isar0, 20) >= 2, 8, false); // ATOMICS
    set(fp == 1, 9, false); // FPHP
    set(simd == 1, 10, false); // ASIMDHP
    set(true, 11, false); // CPUID: `emulate` answers
    set(field(isar0, 28) >= 1, 12, false); // ASIMDRDM
    set(field(isar1, 12) >= 1, 13, false); // JSCVT
    set(field(isar1, 16) >= 1, 14, false); // FCMA
    set(field(isar1, 20) >= 1, 15, false); // LRCPC
    set(field(isar1, 0) >= 1, 16, false); // DCPOP
    set(field(isar0, 32) >= 1, 17, false); // SHA3
    set(field(isar0, 36) >= 1, 18, false); // SM3
    set(field(isar0, 40) >= 1, 19, false); // SM4
    set(field(isar0, 44) >= 1, 20, false); // ASIMDDP
    set(field(isar0, 12) >= 2, 21, false); // SHA512
    set(field(isar0, 48) >= 1, 23, false); // ASIMDFHM
    set(field(pfr0, 48) >= 1, 24, false); // DIT
    set(field(isar1, 20) >= 2, 26, false); // ILRCPC
    set(field(isar0, 52) >= 1, 27, false); // FLAGM
    set(field(pfr1, 4) >= 2, 28, false); // SSBS
    set(field(isar1, 36) >= 1, 29, false); // SB
    set(field(isar1, 0) >= 2, 0, true); // DCPODP
    set(field(isar0, 52) >= 2, 7, true); // FLAGM2
    set(field(isar1, 32) >= 1, 8, true); // FRINT
    set(field(isar1, 52) >= 1, 13, true); // I8MM
    set(field(isar1, 44) >= 1, 14, true); // BF16
    set(field(isar1, 48) >= 1, 15, true); // DGH
    set(field(isar0, 60) >= 1, 16, true); // RNG
    (cap as usize, cap2 as usize)
}
