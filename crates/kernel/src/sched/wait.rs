//! Waiting for a condition.

use alloc::collections::VecDeque;
use alloc::sync::Arc;

use jk_hal::sync::SpinLock;
use jk_hal::time::now_ns;

use super::Thread;

/// Why a wait ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wake {
    /// The condition holds.
    Ready,
    /// The deadline passed first.
    TimedOut,
    /// A signal arrived, or the thread's process is ending.
    Interrupted,
}

/// Threads asleep until something they wait for happens.
pub struct WaitQueue {
    waiters: SpinLock<VecDeque<Arc<Thread>>>,
}

impl WaitQueue {
    /// An empty queue.
    pub const fn new() -> Self {
        Self {
            waiters: SpinLock::new(VecDeque::new()),
        }
    }

    /// Sleeps until `ready` returns true, until `deadline` (nanoseconds
    /// since boot) or, if `interruptible`, until the thread has a signal to
    /// handle. `ready` is evaluated with the queue locked, so a waker that
    /// changes the condition and then calls a `wake` method is never missed.
    pub fn wait(
        &self,
        deadline: Option<u64>,
        interruptible: bool,
        mut ready: impl FnMut() -> bool,
    ) -> Wake {
        let me = super::current();
        loop {
            {
                let mut waiters = self.waiters.lock();
                // Go to sleep first and look second: a wake-up that comes
                // from outside this queue (a signal, a timer) after the
                // checks below then finds a thread it can wake.
                super::prepare_to_block();
                let outcome = if ready() {
                    Some(Wake::Ready)
                } else if interruptible && me.interrupted() {
                    Some(Wake::Interrupted)
                } else if deadline.is_some_and(|d| now_ns() >= d) {
                    Some(Wake::TimedOut)
                } else {
                    None
                };
                let queued = waiters.iter().position(|t| Arc::ptr_eq(t, &me));
                if let Some(outcome) = outcome {
                    super::cancel_block();
                    // Leave the queue, so that a later `wake_one` is not
                    // spent on a thread that is no longer waiting.
                    if let Some(at) = queued {
                        waiters.remove(at);
                    }
                    return outcome;
                }
                if queued.is_none() {
                    waiters.push_back(me.clone());
                }
            }
            let timer = deadline.map(|d| crate::time::add_wake(d, me.clone()));
            super::schedule();
            if let Some(key) = timer {
                crate::time::cancel(key);
            }
        }
    }

    /// Sleeps until `ready` returns true, whatever else happens.
    pub fn wait_until(&self, ready: impl FnMut() -> bool) {
        self.wait(None, false, ready);
    }

    /// Wakes the thread that has waited longest. Returns whether there was one.
    pub fn wake_one(&self) -> bool {
        let thread = self.waiters.lock().pop_front();
        thread.is_some_and(|t| {
            super::wake(&t);
            true
        })
    }

    /// Wakes every waiting thread.
    pub fn wake_all(&self) {
        let woken: VecDeque<_> = core::mem::take(&mut *self.waiters.lock());
        for thread in woken {
            super::wake(&thread);
        }
    }

    /// Whether any thread is waiting.
    pub fn has_waiters(&self) -> bool {
        !self.waiters.lock().is_empty()
    }
}

impl Default for WaitQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// Sleeps the running thread until `deadline` (nanoseconds since boot).
/// Returns `Wake::TimedOut` when the time has passed and
/// `Wake::Interrupted` when a signal cut an interruptible sleep short.
pub fn sleep_until(deadline: u64, interruptible: bool) -> Wake {
    // A queue nobody else knows: only the timer or a signal ends the wait.
    WaitQueue::new().wait(Some(deadline), interruptible, || false)
}
