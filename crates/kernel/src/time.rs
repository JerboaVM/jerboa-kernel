//! Kernel timers.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

use jk_hal::sync::SpinLock;
use jk_hal::time::now_ns;

use crate::sched::{self, Thread};

/// Pending timers by `(deadline, sequence)`: the sequence keeps two timers
/// with the same deadline apart and gives each sleeper a key to cancel with.
static TIMERS: SpinLock<BTreeMap<(u64, u64), Arc<Thread>>> = SpinLock::new(BTreeMap::new());
/// Deadline of the earliest timer, readable without the lock.
static NEXT: AtomicU64 = AtomicU64::new(u64::MAX);
static SEQ: AtomicU64 = AtomicU64::new(0);

/// When the earliest timer is due, or `u64::MAX`.
pub fn next_deadline() -> u64 {
    NEXT.load(Ordering::Acquire)
}

fn publish_next(timers: &BTreeMap<(u64, u64), Arc<Thread>>) {
    NEXT.store(timers.keys().next().map_or(u64::MAX, |k| k.0), Ordering::Release);
}

/// Wakes the threads whose timers are due. Called from the timer interrupt.
pub fn run_expired() {
    let now = now_ns();
    if now < next_deadline() {
        return;
    }
    loop {
        let thread = {
            let mut timers = TIMERS.lock();
            match timers.first_key_value() {
                Some((&key, _)) if key.0 <= now => timers.remove(&key),
                _ => {
                    publish_next(&timers);
                    return;
                }
            }
        };
        if let Some(thread) = thread {
            sched::wake(&thread);
        }
    }
}

/// Sleeps the running thread until `deadline` (in nanoseconds since boot) or
/// until something else wakes it. Returns whether the deadline has passed.
pub fn sleep_until(deadline: u64) -> bool {
    if now_ns() >= deadline {
        return true;
    }
    let key = (deadline, SEQ.fetch_add(1, Ordering::Relaxed));
    {
        let mut timers = TIMERS.lock();
        timers.insert(key, sched::current());
        publish_next(&timers);
        sched::prepare_to_block();
    }
    // This CPU now answers for the new timer: it stays armed for the
    // earliest deadline whether it runs a thread or idles.
    sched::timer_added();
    sched::schedule();
    // Woken early by something else: the timer must not fire later and
    // wake this thread out of an unrelated sleep.
    let mut timers = TIMERS.lock();
    if timers.remove(&key).is_some() {
        publish_next(&timers);
    }
    now_ns() >= deadline
}

/// Sleeps the running thread for at least `ns` nanoseconds.
pub fn sleep(ns: u64) {
    let deadline = now_ns().saturating_add(ns);
    while !sleep_until(deadline) {}
}
