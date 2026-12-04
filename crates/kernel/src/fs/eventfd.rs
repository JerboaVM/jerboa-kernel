//! `eventfd`: a 64-bit counter a program can wait on.

use core::any::Any;

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::Stat;
use jk_hal::sync::SpinLock;

use super::{Events, File, POLLIN, POLLOUT, PollHub, wait_result};
use crate::uaccess::UserIo;

pub const EFD_SEMAPHORE: u32 = 1;

pub struct EventFd {
    count: SpinLock<u64>,
    semaphore: bool,
    hub: PollHub,
}

impl EventFd {
    pub fn new(initial: u64, semaphore: bool) -> Self {
        Self {
            count: SpinLock::new(initial),
            semaphore,
            hub: PollHub::new(),
        }
    }
}

impl File for EventFd {
    fn read(&self, io: &mut UserIo, nonblock: bool) -> Result<usize, Errno> {
        if io.remaining() < 8 {
            return Err(Errno::EINVAL);
        }
        loop {
            let value = {
                let mut count = self.count.lock();
                match *count {
                    0 => None,
                    n if self.semaphore => {
                        *count = n - 1;
                        Some(1)
                    }
                    n => {
                        *count = 0;
                        Some(n)
                    }
                }
            };
            if let Some(value) = value {
                self.hub.notify();
                return io.put(&value.to_le_bytes());
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            wait_result(self.hub.wait(None, || *self.count.lock() != 0))?;
        }
    }

    fn write(&self, io: &mut UserIo, nonblock: bool) -> Result<usize, Errno> {
        let mut raw = [0u8; 8];
        if io.remaining() < 8 || io.take(&mut raw)? < 8 {
            return Err(Errno::EINVAL);
        }
        let add = u64::from_le_bytes(raw);
        if add == u64::MAX {
            return Err(Errno::EINVAL);
        }
        loop {
            {
                let mut count = self.count.lock();
                // The counter never reaches the all-ones value.
                if let Some(sum) = count.checked_add(add).filter(|s| *s != u64::MAX) {
                    *count = sum;
                    drop(count);
                    self.hub.notify();
                    return Ok(8);
                }
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            wait_result(self.hub.wait(None, || {
                self.count
                    .lock()
                    .checked_add(add)
                    .is_some_and(|s| s != u64::MAX)
            }))?;
        }
    }

    fn poll(&self) -> Events {
        let count = *self.count.lock();
        let mut events = 0;
        if count != 0 {
            events |= POLLIN;
        }
        if count < u64::MAX - 1 {
            events |= POLLOUT;
        }
        events
    }

    fn hub(&self) -> Option<&PollHub> {
        Some(&self.hub)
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
