//! The clock and the per-CPU timer.

use crate::arch;

/// Nanoseconds since boot, monotonic, the same on every CPU.
pub fn now_ns() -> u64 {
    arch::now_ns()
}

/// Arms this CPU's timer to fire at `deadline_ns` (as [`now_ns`] counts), or
/// disarms it with `None`. A deadline in the past fires at once.
///
/// The timer is written only to make it fire sooner. One that is set
/// for an earlier time than is now wanted, or that is no longer wanted
/// at all, is left: it fires, the kernel finds nothing due and sets it
/// for what comes next. Under a hypervisor every write of the timer is
/// a visit to it, and a thread that sleeps and wakes moves the deadline
/// twice; an interrupt too many now and then costs far less.
pub fn set_timer(deadline_ns: Option<u64>) {
    let cpu = crate::cpu::this();
    let Some(deadline) = deadline_ns else {
        return;
    };
    if deadline >= cpu.timer_armed.get() {
        return;
    }
    cpu.timer_armed.set(deadline);
    cpu.timer_writes
        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    arch::set_timer(Some(deadline));
}

/// The timer of this CPU fired: it is not set any more. Called by the
/// interrupt's entry, before the kernel is told.
pub(crate) fn timer_fired() {
    crate::cpu::this().timer_armed.set(u64::MAX);
}
