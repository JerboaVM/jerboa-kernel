//! The clock and the per-CPU timer.

use crate::arch;

/// Nanoseconds since boot, monotonic, the same on every CPU.
pub fn now_ns() -> u64 {
    arch::now_ns()
}

/// Arms this CPU's timer to fire at `deadline_ns` (as [`now_ns`] counts), or
/// disarms it with `None`. A deadline in the past fires at once.
pub fn set_timer(deadline_ns: Option<u64>) {
    arch::set_timer(deadline_ns);
}
