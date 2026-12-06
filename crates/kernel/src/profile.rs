//! A sampling profiler: where the CPUs are, counted.
//!
//! `profile=HZ` on the command line makes every CPU's timer fire that
//! often and count the address it interrupted. At the end the addresses
//! with most samples are printed, one a line, and `cargo xtask profile`
//! turns them into functions. It answers "where does the time go" on a
//! machine nobody can attach a profiler to.
//!
//! What it cannot see: code that runs with interrupts off is counted at
//! the instruction that turns them on again. A CPU that is halted is
//! counted where it halts, which reads as idle time.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use jk_hal::cpu::{self, MAX_CPUS};

use crate::println;

/// Nanoseconds between two samples of a CPU; 0 when nobody profiles.
static PERIOD_NS: AtomicU64 = AtomicU64::new(0);
/// When each CPU is next sampled.
static NEXT: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Addresses and how often each was seen: a table that is never grown
/// or locked, because it is written from an interrupt.
const SLOTS: usize = 1 << 14;
static ADDRS: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
static COUNTS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
/// Samples of addresses the table had no room for.
static LOST: AtomicU64 = AtomicU64::new(0);

/// The most lines the report prints.
const REPORT: usize = 600;

/// Starts sampling `hz` times a second on every CPU. Out of range is
/// brought in: a sample costs an interrupt.
pub fn start(hz: u64) {
    let hz = hz.clamp(10, 20_000);
    PERIOD_NS.store(1_000_000_000 / hz, Ordering::Relaxed);
}

/// When the running CPU must be interrupted next for a sample, or
/// `u64::MAX`.
pub fn deadline(this: usize) -> u64 {
    if PERIOD_NS.load(Ordering::Relaxed) == 0 {
        return u64::MAX;
    }
    NEXT[this].load(Ordering::Relaxed)
}

/// From the timer interrupt: counts where this CPU was, if a sample is
/// due.
pub fn tick(this: usize, now: u64) {
    let period = PERIOD_NS.load(Ordering::Relaxed);
    if period == 0 || now < NEXT[this].load(Ordering::Relaxed) {
        return;
    }
    NEXT[this].store(now + period, Ordering::Relaxed);
    let pc = cpu::interrupted_pc();
    if pc == 0 {
        return;
    }
    // Fibonacci hashing of the address, then the next free slot.
    let mut slot = (pc.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40) % SLOTS;
    for _ in 0..64 {
        let held = ADDRS[slot].load(Ordering::Relaxed);
        if held == pc
            || (held == 0
                && ADDRS[slot]
                    .compare_exchange(0, pc, Ordering::Relaxed, Ordering::Relaxed)
                    .map_or_else(|other| other == pc, |_| true))
        {
            COUNTS[slot].fetch_add(1, Ordering::Relaxed);
            return;
        }
        slot = (slot + 1) % SLOTS;
    }
    LOST.fetch_add(1, Ordering::Relaxed);
}

/// Prints what was counted, the most seen first.
pub fn report() {
    let period = PERIOD_NS.swap(0, Ordering::Relaxed);
    if period == 0 {
        return;
    }
    let mut seen: Vec<(u64, usize)> = (0..SLOTS)
        .filter_map(|i| {
            let count = COUNTS[i].load(Ordering::Relaxed);
            (count != 0).then(|| (count, ADDRS[i].load(Ordering::Relaxed)))
        })
        .collect();
    seen.sort_unstable_by(|a, b| b.cmp(a));
    let total: u64 = seen.iter().map(|(count, _)| count).sum();
    println!(
        "profile: {total} samples every {} us, {} addresses, {} samples lost",
        period / 1000,
        seen.len(),
        LOST.load(Ordering::Relaxed)
    );
    let unlisted: u64 = seen.iter().skip(REPORT).map(|(count, _)| count).sum();
    for (count, addr) in seen.iter().take(REPORT) {
        println!("profile: {addr:#x} {count}");
    }
    if unlisted != 0 {
        println!("profile: the rest {unlisted}");
    }
}
