//! Kernel timers and the clocks.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

use jk_hal::sync::SpinLock;
use jk_hal::time::now_ns;

use crate::sched::{self, Thread};

/// Something to run when a timer is due. Called from the timer interrupt:
/// it must not block, and must take only locks that are never held across
/// a sleep (every spin lock of the kernel qualifies).
pub trait TimerHandler: Send + Sync {
    fn fire(&self);
}

enum Action {
    Wake(Arc<Thread>),
    Call(Arc<dyn TimerHandler>),
}

/// Identifies a pending timer, to cancel it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct TimerKey(u64, u64);

/// Pending timers by `(deadline, sequence)`: the sequence keeps two timers
/// with the same deadline apart.
static TIMERS: SpinLock<BTreeMap<TimerKey, Action>> = SpinLock::new(BTreeMap::new());
/// Deadline of the earliest timer, readable without the lock.
static NEXT: AtomicU64 = AtomicU64::new(u64::MAX);
static SEQ: AtomicU64 = AtomicU64::new(0);

/// Wall-clock time at boot, in nanoseconds since the Unix epoch. Zero until
/// the host tells the kernel the time.
static REALTIME_AT_BOOT: AtomicU64 = AtomicU64::new(0);

/// Nanoseconds since the Unix epoch (`CLOCK_REALTIME`).
pub fn realtime_ns() -> u64 {
    REALTIME_AT_BOOT
        .load(Ordering::Relaxed)
        .wrapping_add(now_ns())
}

/// Sets the wall clock to `ns` since the Unix epoch.
pub fn set_realtime(ns: u64) {
    let offset = ns.wrapping_sub(now_ns());
    REALTIME_AT_BOOT.store(offset, Ordering::Relaxed);
    crate::vdso::set_realtime_offset(offset);
}

/// What to add to a monotonic time to get wall-clock time.
pub fn realtime_offset() -> u64 {
    REALTIME_AT_BOOT.load(Ordering::Relaxed)
}

/// When the earliest timer is due, or `u64::MAX`.
pub fn next_deadline() -> u64 {
    NEXT.load(Ordering::Acquire)
}

fn publish_next(timers: &BTreeMap<TimerKey, Action>) {
    NEXT.store(
        timers.keys().next().map_or(u64::MAX, |k| k.0),
        Ordering::Release,
    );
}

fn add(deadline: u64, action: Action) -> TimerKey {
    let key = TimerKey(deadline, SEQ.fetch_add(1, Ordering::Relaxed));
    {
        let mut timers = TIMERS.lock();
        timers.insert(key, action);
        publish_next(&timers);
    }
    // This CPU now answers for the new timer: it stays armed for the
    // earliest deadline whether it runs a thread or idles.
    sched::timer_added();
    key
}

/// Wakes `thread` at `deadline` (nanoseconds since boot).
pub fn add_wake(deadline: u64, thread: Arc<Thread>) -> TimerKey {
    add(deadline, Action::Wake(thread))
}

/// Calls `handler` at `deadline` (nanoseconds since boot).
pub fn add_call(deadline: u64, handler: Arc<dyn TimerHandler>) -> TimerKey {
    add(deadline, Action::Call(handler))
}

/// Cancels a timer. Returns whether it was still pending: `false` means it
/// has fired or is firing now.
pub fn cancel(key: TimerKey) -> bool {
    let mut timers = TIMERS.lock();
    let pending = timers.remove(&key).is_some();
    if pending {
        publish_next(&timers);
    }
    pending
}

/// Runs the timers that are due. Called from the timer interrupt.
pub fn run_expired() {
    let now = now_ns();
    if now < next_deadline() {
        return;
    }
    loop {
        let action = {
            let mut timers = TIMERS.lock();
            match timers.first_key_value() {
                Some((&key, _)) if key.0 <= now => timers.remove(&key),
                _ => {
                    publish_next(&timers);
                    return;
                }
            }
        };
        match action {
            Some(Action::Wake(thread)) => {
                sched::wake(&thread);
            }
            Some(Action::Call(handler)) => handler.fire(),
            None => {}
        }
    }
}

/// A timer that fires once or periodically and can be re-armed: what
/// `timerfd`, `setitimer` and POSIX timers are built on.
pub struct Periodic {
    state: SpinLock<PeriodicState>,
    /// Called with the number of periods that elapsed, from the timer
    /// interrupt.
    on_fire: alloc::boxed::Box<dyn Fn(u64) + Send + Sync>,
    me: alloc::sync::Weak<Periodic>,
}

struct PeriodicState {
    /// When the timer next fires, in nanoseconds since boot.
    deadline: Option<u64>,
    interval: u64,
    key: Option<TimerKey>,
    /// Counts `set` calls: a firing that raced one is recognized by its
    /// stale generation and dropped.
    generation: u64,
}

struct Shot {
    timer: alloc::sync::Weak<Periodic>,
    generation: u64,
}

impl TimerHandler for Shot {
    fn fire(&self) {
        if let Some(timer) = self.timer.upgrade() {
            timer.fired(self.generation);
        }
    }
}

impl Periodic {
    pub fn new(on_fire: impl Fn(u64) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            state: SpinLock::new(PeriodicState {
                deadline: None,
                interval: 0,
                key: None,
                generation: 0,
            }),
            on_fire: alloc::boxed::Box::new(on_fire),
            me: me.clone(),
        })
    }

    fn arm(&self, state: &mut PeriodicState, deadline: u64) {
        state.deadline = Some(deadline);
        let shot = Arc::new(Shot {
            timer: self.me.clone(),
            generation: state.generation,
        });
        state.key = Some(add_call(deadline, shot));
    }

    #[allow(
        clippy::manual_checked_ops,
        reason = "a one-shot timer is the zero interval, not a failed division"
    )]
    fn fired(&self, generation: u64) {
        let periods = {
            let mut state = self.state.lock();
            if state.generation != generation {
                return;
            }
            let Some(deadline) = state.deadline else {
                return;
            };
            state.key = None;
            if state.interval == 0 {
                state.deadline = None;
                1
            } else {
                // Periods that passed while the timer could not run count
                // too; the next expiration stays on the grid.
                let late = now_ns().saturating_sub(deadline) / state.interval;
                let next = deadline + (late + 1) * state.interval;
                self.arm(&mut state, next);
                late + 1
            }
        };
        (self.on_fire)(periods);
    }

    /// Arms the timer to fire at `deadline` (since boot) and then every
    /// `interval` nanoseconds; `None` disarms it. Returns what
    /// [`Periodic::get`] would have before the call.
    pub fn set(&self, deadline: Option<u64>, interval: u64) -> (u64, u64) {
        let mut state = self.state.lock();
        let old = Self::remaining(&state);
        if let Some(key) = state.key.take() {
            cancel(key);
        }
        state.generation += 1;
        state.interval = interval;
        state.deadline = None;
        if let Some(deadline) = deadline {
            self.arm(&mut state, deadline);
        }
        old
    }

    fn remaining(state: &PeriodicState) -> (u64, u64) {
        // An armed timer never reports zero left: zero means disarmed.
        (
            state
                .deadline
                .map_or(0, |d| d.saturating_sub(now_ns()).max(1)),
            state.interval,
        )
    }

    /// Time until the next expiration and the interval, in nanoseconds;
    /// `(0, _)` when the timer is not armed.
    pub fn get(&self) -> (u64, u64) {
        Self::remaining(&self.state.lock())
    }
}

impl Drop for Periodic {
    fn drop(&mut self) {
        if let Some(key) = self.state.lock().key.take() {
            cancel(key);
        }
    }
}
