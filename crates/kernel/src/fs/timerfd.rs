//! `timerfd`: a timer read through a descriptor.

use alloc::sync::Arc;
use core::any::Any;
use core::sync::atomic::{AtomicU64, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::Stat;

use super::{Events, File, POLLIN, PollHub, wait_result};
use crate::time::Periodic;
use crate::uaccess::UserIo;

/// What the timer's firing and the descriptor's readers share.
struct Shared {
    /// Expirations since the last read.
    expirations: AtomicU64,
    hub: PollHub,
}

pub struct TimerFd {
    shared: Arc<Shared>,
    timer: Arc<Periodic>,
    /// Whether deadlines follow the wall clock (`CLOCK_REALTIME`).
    pub realtime: bool,
}

impl TimerFd {
    pub fn new(realtime: bool) -> Self {
        let shared = Arc::new(Shared {
            expirations: AtomicU64::new(0),
            hub: PollHub::new(),
        });
        let on_fire = shared.clone();
        let timer = Periodic::new(move |periods| {
            on_fire.expirations.fetch_add(periods, Ordering::AcqRel);
            on_fire.hub.notify();
        });
        Self {
            shared,
            timer,
            realtime,
        }
    }

    /// Arms the timer to fire at `deadline` (since boot) and then every
    /// `interval` nanoseconds; `None` disarms it. Returns the time that
    /// was left and the old interval.
    pub fn set(&self, deadline: Option<u64>, interval: u64) -> (u64, u64) {
        let old = self.timer.set(deadline, interval);
        self.shared.expirations.store(0, Ordering::Release);
        old
    }

    /// Time until the next expiration and the interval, in nanoseconds.
    pub fn get(&self) -> (u64, u64) {
        self.timer.get()
    }
}

impl File for TimerFd {
    fn read(&self, io: &mut UserIo, nonblock: bool) -> Result<usize, Errno> {
        if io.remaining() < 8 {
            return Err(Errno::EINVAL);
        }
        loop {
            let count = self.shared.expirations.swap(0, Ordering::AcqRel);
            if count != 0 {
                return io.put(&count.to_le_bytes());
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            wait_result(self.shared.hub.wait(None, || {
                self.shared.expirations.load(Ordering::Acquire) != 0
            }))?;
        }
    }

    fn poll(&self) -> Events {
        if self.shared.expirations.load(Ordering::Acquire) != 0 {
            POLLIN
        } else {
            0
        }
    }

    fn hub(&self) -> Option<&PollHub> {
        Some(&self.shared.hub)
    }

    fn stat(&self) -> Stat {
        Stat {
            mode: 0o600,
            nlink: 1,
            blksize: 4096,
            ..Stat::default()
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
