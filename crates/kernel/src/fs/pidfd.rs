//! A descriptor of a process (`pidfd_open`): a name for it that cannot
//! come to mean another process once it ends and its number is given
//! again.

use alloc::sync::{Arc, Weak};
use core::any::Any;

use jk_core::abi::stat::Stat;

use super::{Events, File, POLLIN};
use crate::process::Process;

pub struct PidFd {
    pub pid: u32,
    process: Weak<Process>,
}

impl PidFd {
    pub fn new(process: &Arc<Process>) -> PidFd {
        PidFd {
            pid: process.pid,
            process: Arc::downgrade(process),
        }
    }

    /// The process, while its number is still its own: until it has
    /// been waited for.
    pub fn process(&self) -> Option<Arc<Process>> {
        let p = self.process.upgrade()?;
        crate::process::find(p.pid)
            .filter(|q| Arc::ptr_eq(q, &p))
            .map(|_| p)
    }
}

impl File for PidFd {
    /// Readable once the process has ended. Without a hub, an `epoll` on
    /// it learns this only when something else wakes it.
    fn poll(&self) -> Events {
        match self.process.upgrade() {
            Some(p) if !p.ended() => 0,
            _ => POLLIN,
        }
    }

    fn stat(&self) -> Stat {
        Stat {
            nlink: 1,
            ..Stat::default()
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
