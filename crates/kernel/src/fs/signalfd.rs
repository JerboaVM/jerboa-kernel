//! `signalfd`: the signals of a set, read from a descriptor instead of
//! delivered to a handler.
//!
//! The descriptor has no signals of its own. A read takes what is pending
//! for whoever reads, and readiness is asked on behalf of whoever asks:
//! a copy of the process that inherited the descriptor reads its own
//! signals from it.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::Stat;
use jk_hal::sync::SpinLock;

use super::{Events, File, POLLIN, PollHub, wait_result};
use crate::signal::{self, SigInfo};
use crate::uaccess::UserIo;

/// The size of `struct signalfd_siginfo`.
const RECORD: usize = 128;

pub struct SignalFd {
    mask: AtomicU64,
    hub: PollHub,
}

/// Every descriptor of the kind, to tell when a signal arrives.
static ALL: SpinLock<Vec<Weak<SignalFd>>> = SpinLock::new(Vec::new());
/// How many there are, read without the lock: with none, which is every
/// program that does not use them, a signal costs one load here.
static COUNT: AtomicUsize = AtomicUsize::new(0);

impl SignalFd {
    pub fn new(mask: u64) -> Arc<Self> {
        let fd = Arc::new(Self {
            mask: AtomicU64::new(mask),
            hub: PollHub::new(),
        });
        let mut all = ALL.lock();
        all.push(Arc::downgrade(&fd));
        COUNT.store(all.len(), Ordering::Release);
        fd
    }

    pub fn set_mask(&self, mask: u64) {
        self.mask.store(mask, Ordering::Release);
        self.hub.notify();
    }

    fn mask(&self) -> u64 {
        self.mask.load(Ordering::Acquire)
    }
}

impl Drop for SignalFd {
    fn drop(&mut self) {
        let mut all = ALL.lock();
        all.retain(|fd| fd.strong_count() > 0);
        COUNT.store(all.len(), Ordering::Release);
    }
}

/// Signal `sig` became pending for somebody: whoever waits on a
/// descriptor that reads it looks again.
pub fn arrived(sig: u8) {
    if COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let watching: Vec<Arc<SignalFd>> = ALL
        .lock()
        .iter()
        .filter_map(Weak::upgrade)
        .filter(|fd| fd.mask() & signal::bit(sig) != 0)
        .collect();
    for fd in watching {
        fd.hub.notify();
    }
}

fn record(info: &SigInfo) -> [u8; RECORD] {
    // ssi_signo, ssi_errno, ssi_code, ssi_pid, ssi_uid, ... ssi_status
    // at 40, ssi_addr at 72.
    let mut out = [0u8; RECORD];
    out[0..4].copy_from_slice(&u32::from(info.signo).to_le_bytes());
    out[8..12].copy_from_slice(&info.code.to_le_bytes());
    if info.code == signal::SI_KERNEL || info.code > 0 && !signal::from_child(info) {
        out[72..80].copy_from_slice(&info.fields[0].to_le_bytes());
    } else {
        out[12..16].copy_from_slice(&(info.fields[0] as u32).to_le_bytes());
        out[16..20].copy_from_slice(&((info.fields[0] >> 32) as u32).to_le_bytes());
        out[40..44].copy_from_slice(&(info.fields[1] as u32).to_le_bytes());
    }
    out
}

impl File for SignalFd {
    fn read(&self, io: &mut UserIo, nonblock: bool) -> Result<usize, Errno> {
        if io.remaining() < RECORD {
            return Err(Errno::EINVAL);
        }
        loop {
            let mut any = false;
            while io.remaining() >= RECORD {
                let Some(info) = signal::take_pending(self.mask()) else {
                    break;
                };
                any = true;
                io.put(&record(&info))?;
            }
            if any {
                return Ok(io.done());
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            wait_result(self.hub.wait(None, || signal::pending() & self.mask() != 0))?;
        }
    }

    fn poll(&self) -> Events {
        if signal::pending() & self.mask() != 0 {
            POLLIN
        } else {
            0
        }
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
