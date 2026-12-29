//! Bit-exact floating point: hashes the results of every translated operation
//! over awkward operands (zeros, denormals, infinities, NaNs, near-overflow),
//! under each rounding mode and with flush-to-zero, and checks that FPSR's
//! flags are exact from the program's first access to that register on.
//! The hashes must be the same on hardware and on every kernel.

use std::arch::asm;
use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Every hash below, combined, as an Apple M5 computes them.
const HARDWARE: u64 = 0x41150862d5e53e10;
static TOTAL: AtomicU64 = AtomicU64::new(0);

const D: [u64; 14] = [
    0,
    1 << 63,
    1,
    0x000f_ffff_ffff_ffff,
    0x0010_0000_0000_0000,
    0x3ff0_0000_0000_0000,
    0xbff8_0000_0000_0000,
    0x3fd5_5555_5555_5555,
    0x7fef_ffff_ffff_ffff,
    0x7ff0_0000_0000_0000,
    0xfff0_0000_0000_0000,
    0x7ff8_0000_0000_1234,
    0x7ff0_0000_0000_4321,
    0x41ef_ffff_ffe0_0001,
];

fn next(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

/// Operands: half from the table above, half random bits.
fn operand(seed: &mut u64) -> u64 {
    let r = next(seed);
    if r & 1 == 0 {
        D[(r >> 8) as usize % D.len()]
    } else {
        next(seed)
    }
}

fn mix(hash: &mut u64, value: u64) {
    *hash = (hash.rotate_left(7) ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
}

macro_rules! run {
    ($name:literal, $seed:expr, $code:literal) => {{
        let mut seed: u64 = $seed;
        let mut hash = 0u64;
        for _ in 0..60_000 {
            let v: [u64; 6] = core::array::from_fn(|_| operand(&mut seed));
            let mut out = [0u64; 2];
            // SAFETY: loads and stores the arrays named, and clobbers only v0..v3.
            unsafe {
                asm!(
                    "ldp q1, q2, [{v}]",
                    "ldr q0, [{v}, #32]",
                    $code,
                    "str q0, [{o}]",
                    v = in(reg) v.as_ptr(), o = in(reg) out.as_mut_ptr(),
                    out("v0") _, out("v1") _, out("v2") _, out("x9") _,
                );
            }
            mix(&mut hash, out[0]);
            mix(&mut hash, out[1]);
        }
        println!("{:<10} {hash:016x}", $name);
        let mut total = TOTAL.load(Relaxed);
        mix(&mut total, hash);
        TOTAL.store(total, Relaxed);
    }};
}

fn all(title: &str) {
    println!("-- {title}");
    run!("fadd d", 11, "fadd d0, d1, d2");
    run!("fsub d", 12, "fsub d0, d1, d2");
    run!("fmul d", 13, "fmul d0, d1, d2");
    run!("fnmul d", 14, "fnmul d0, d1, d2");
    run!("fdiv d", 15, "fdiv d0, d1, d2");
    run!("fsqrt d", 16, "fsqrt d0, d1");
    run!("fmadd d", 17, "fmadd d0, d1, d2, d0");
    run!("fnmsub d", 18, "fnmsub d0, d1, d2, d0");
    run!("fadd s", 21, "fadd s0, s1, s2");
    run!("fmul s", 22, "fmul s0, s1, s2");
    run!("fdiv s", 23, "fdiv s0, s1, s2");
    run!("fsqrt s", 24, "fsqrt s0, s1");
    run!("fmsub s", 25, "fmsub s0, s1, s2, s0");
    run!("fcvt s,d", 26, "fcvt s0, d1");
    run!("fcvt d,s", 27, "fcvt d0, s1");
    run!("scvtf", 28, "ldr x9, [{v}]\nscvtf d0, x9");
    run!("ucvtf s", 29, "ldr x9, [{v}]\nucvtf s0, x9");
    run!("fcvtzs", 30, "fcvtzs x9, d1\nfmov d0, x9");
    run!("fadd 2d", 31, "fadd v0.2d, v1.2d, v2.2d");
    run!("fmul 2d", 32, "fmul v0.2d, v1.2d, v2.2d");
    run!("fdiv 4s", 33, "fdiv v0.4s, v1.4s, v2.4s");
    run!("fsub 2s", 34, "fsub v0.2s, v1.2s, v2.2s");
    run!("fabd 4s", 35, "fabd v0.4s, v1.4s, v2.4s");
    run!("fsqrt 2d", 36, "fsqrt v0.2d, v1.2d");
    run!("fmla 2d", 37, "fmla v0.2d, v1.2d, v2.2d");
    run!("fmls 4s", 38, "fmls v0.4s, v1.4s, v2.4s");
    run!("fmla lane", 39, "fmla v0.4s, v1.4s, v2.s[1]");
    run!("faddp 4s", 40, "faddp v0.4s, v1.4s, v2.4s");
    run!("faddp 2d", 41, "faddp v0.2d, v1.2d, v2.2d");
    run!("fmulx 2d", 42, "fmulx v0.2d, v1.2d, v2.2d");
}

fn fpcr(value: u64) {
    // SAFETY: only the rounding and flush bits, restored to 0 by the caller.
    unsafe { asm!("msr fpcr, {}", in(reg) value) }
}

/// The flags `f` leaves, warmed up first so that its code is translated.
fn flags(name: &str, want: u64, f: impl Fn()) {
    let got: u64;
    for _ in 0..20_000 {
        f();
    }
    // SAFETY: FPSR holds only status flags.
    unsafe { asm!("msr fpsr, xzr") };
    f();
    // SAFETY: as above.
    unsafe { asm!("mrs {}, fpsr", out(reg) got) };
    println!(
        "flags {name:<12} {got:#x}{}",
        if got == want { "" } else { " WRONG" }
    );
    assert_eq!(got, want, "{name}");
}

pub fn main() {
    all("nearest");
    // Printing formats no floats, so the modes below cover `run!` alone.
    for (title, value) in [
        ("up", 1 << 22),
        ("down", 2 << 22),
        ("zero", 3 << 22),
        ("flush", 1 << 24),
    ] {
        fpcr(value);
        all(title);
        fpcr(0);
    }
    let bb = black_box::<f64>;
    flags("exact", 0, || {
        let _ = black_box(bb(1.5) + bb(2.0));
    });
    flags("inexact", 0x10, || {
        let _ = black_box(bb(1.0) / bb(3.0));
    });
    flags("by zero", 0x2, || {
        let _ = black_box(bb(1.0) / bb(0.0));
    });
    flags("invalid", 0x1, || {
        let _ = black_box(bb(0.0) / bb(0.0));
    });
    flags("overflow", 0x14, || {
        let _ = black_box(bb(f64::MAX) * bb(2.0));
    });
    flags("underflow", 0x18, || {
        let _ = black_box(bb(f64::MIN_POSITIVE) * bb(1.0e-3));
    });
    all("nearest, flags exact");
    let total = TOTAL.load(Relaxed);
    println!("total {total:#018x}");
    assert_eq!(total, HARDWARE, "not what the hardware computes");
}
