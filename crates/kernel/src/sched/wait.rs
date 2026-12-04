//! Waiting for a condition.

use alloc::collections::VecDeque;
use alloc::sync::Arc;

use jk_hal::sync::SpinLock;

use super::Thread;

/// Threads asleep until something they wait for happens.
pub struct WaitQueue {
    waiters: SpinLock<VecDeque<Arc<Thread>>>,
}

impl WaitQueue {
    /// An empty queue.
    pub const fn new() -> Self {
        Self { waiters: SpinLock::new(VecDeque::new()) }
    }

    /// Sleeps until `ready` returns true. `ready` is evaluated with the
    /// queue locked, so a waker that changes the condition and then calls
    /// [`WaitQueue::wake_all`] is never missed.
    pub fn wait_until(&self, mut ready: impl FnMut() -> bool) {
        loop {
            {
                let mut waiters = self.waiters.lock();
                let me = super::current();
                let queued = waiters.iter().position(|t| Arc::ptr_eq(t, &me));
                if ready() {
                    // Woken by something other than this queue: leave it, so
                    // a later `wake_one` is not spent on a thread that left.
                    if let Some(at) = queued {
                        waiters.remove(at);
                    }
                    return;
                }
                if queued.is_none() {
                    waiters.push_back(me);
                }
                super::prepare_to_block();
            }
            super::schedule();
        }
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
}

impl Default for WaitQueue {
    fn default() -> Self {
        Self::new()
    }
}
