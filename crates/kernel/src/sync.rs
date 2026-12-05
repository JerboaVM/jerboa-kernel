//! Locks for code that may sleep.

use alloc::boxed::Box;
use core::ops::{Deref, DerefMut};

use jk_hal::sync::SpinLock;

use crate::sched::wait::WaitQueue;

/// A lock whose holder may sleep (wait for a disk, for memory), and whose
/// waiters sleep instead of spinning.
///
/// The value lives in a box that the holder takes out and puts back: the
/// exclusive access is ownership, which needs no unsafe code.
pub struct Mutex<T> {
    slot: SpinLock<Option<Box<T>>>,
    waiters: WaitQueue,
}

impl<T> Mutex<T> {
    pub fn new(value: T) -> Self {
        Self {
            slot: SpinLock::new(Some(Box::new(value))),
            waiters: WaitQueue::new(),
        }
    }

    /// Takes the lock, sleeping while another thread holds it. A thread
    /// that takes a lock it already holds sleeps for ever.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        let mut value = None;
        self.waiters.wait_until(|| {
            value = self.slot.lock().take();
            value.is_some()
        });
        MutexGuard { mutex: self, value }
    }

    /// Takes the lock if nobody holds it.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        let value = self.slot.lock().take()?;
        Some(MutexGuard {
            mutex: self,
            value: Some(value),
        })
    }
}

/// Holds a [`Mutex`]; gives it back when dropped.
pub struct MutexGuard<'a, T> {
    mutex: &'a Mutex<T>,
    /// Always there until the guard is dropped.
    value: Option<Box<T>>,
}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.value.as_deref().expect("a guard holds the value")
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.value.as_deref_mut().expect("a guard holds the value")
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        *self.mutex.slot.lock() = self.value.take();
        self.mutex.waiters.wake_one();
    }
}
