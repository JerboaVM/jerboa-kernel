//! `epoll`: waiting on many files at once.
//!
//! Each registered file has an item that observes the file's hub. When the
//! file announces a change the item moves to the instance's ready list;
//! `epoll_wait` asks each ready file what it has and reports it. A
//! level-triggered item stays on the list while the file stays ready.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::Stat;
use jk_hal::sync::SpinLock;

use super::{Events, File, Observer, OpenFile, POLLERR, POLLHUP, POLLIN, PollHub};
use crate::sched::wait::Wake;

pub const EPOLL_CTL_ADD: usize = 1;
pub const EPOLL_CTL_DEL: usize = 2;
pub const EPOLL_CTL_MOD: usize = 3;

pub const EPOLLONESHOT: u32 = 1 << 30;
pub const EPOLLET: u32 = 1 << 31;
const EPOLLEXCLUSIVE: u32 = 1 << 28;
const EPOLLWAKEUP: u32 = 1 << 29;
/// The bits of an event mask that name readiness.
const READINESS: u32 = 0x0000_ffff;

struct Item {
    epoll: Weak<Epoll>,
    key: (usize, usize),
    /// Weak: closing the last descriptor of a file removes it from every
    /// instance, as on Linux.
    file: Weak<OpenFile>,
    /// The event mask and the user's data word.
    interest: SpinLock<(u32, u64)>,
    /// Whether the item is on the ready list.
    queued: AtomicBool,
}

impl Observer for Item {
    fn notify(&self) {
        if let Some(epoll) = self.epoll.upgrade() {
            epoll.mark_ready(self);
        }
    }
}

struct Inner {
    /// By descriptor number and file identity: the same file registered
    /// under two descriptors is two items.
    items: BTreeMap<(usize, usize), Arc<Item>>,
    ready: VecDeque<Arc<Item>>,
}

pub struct Epoll {
    inner: SpinLock<Inner>,
    /// Wakes the threads in `epoll_wait`, and whoever watches this
    /// instance from another one.
    hub: PollHub,
    me: Weak<Epoll>,
}

fn identity(file: &Arc<OpenFile>) -> usize {
    Arc::as_ptr(file) as usize
}

impl Epoll {
    pub fn new() -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            inner: SpinLock::new(Inner {
                items: BTreeMap::new(),
                ready: VecDeque::new(),
            }),
            hub: PollHub::new(),
            me: me.clone(),
        })
    }

    fn mark_ready(&self, item: &Item) {
        {
            let mut inner = self.inner.lock();
            if item.queued.swap(true, Ordering::AcqRel) {
                return;
            }
            // The list holds strong references; find this item's. It is
            // gone if the item was removed while the file announced.
            let Some(strong) = inner
                .items
                .get(&item.key)
                .filter(|i| core::ptr::eq(Arc::as_ptr(i), item))
                .cloned()
            else {
                item.queued.store(false, Ordering::Release);
                return;
            };
            inner.ready.push_back(strong);
        }
        self.hub.notify();
    }

    pub fn ctl(
        &self,
        op: usize,
        fd: usize,
        file: &Arc<OpenFile>,
        events: u32,
        data: u64,
    ) -> Result<(), Errno> {
        let key = (fd, identity(file));
        // An instance watching itself would never settle.
        if file
            .file
            .as_any()
            .downcast_ref::<Epoll>()
            .is_some_and(|other| core::ptr::eq(other, self))
        {
            return Err(Errno::EINVAL);
        }
        let events = events & !(EPOLLEXCLUSIVE | EPOLLWAKEUP);
        match op {
            EPOLL_CTL_ADD => {
                // A file that is always ready has nothing to wait for.
                let hub = file.file.hub().ok_or(Errno::EPERM)?;
                let item = Arc::new(Item {
                    epoll: self.me.clone(),
                    key,
                    file: Arc::downgrade(file),
                    interest: SpinLock::new((events, data)),
                    queued: AtomicBool::new(false),
                });
                {
                    let mut inner = self.inner.lock();
                    if inner.items.contains_key(&key) {
                        return Err(Errno::EEXIST);
                    }
                    inner.items.insert(key, item.clone());
                }
                let observer: Arc<dyn Observer> = item.clone();
                hub.add(Arc::downgrade(&observer));
                // It may be ready already.
                self.mark_ready(&item);
                Ok(())
            }
            EPOLL_CTL_MOD => {
                let item = self
                    .inner
                    .lock()
                    .items
                    .get(&key)
                    .cloned()
                    .ok_or(Errno::ENOENT)?;
                *item.interest.lock() = (events, data);
                self.mark_ready(&item);
                Ok(())
            }
            EPOLL_CTL_DEL => {
                let item = {
                    let mut inner = self.inner.lock();
                    let item = inner.items.remove(&key).ok_or(Errno::ENOENT)?;
                    inner.ready.retain(|i| !Arc::ptr_eq(i, &item));
                    item
                };
                if let Some(hub) = file.file.hub() {
                    let observer: Arc<dyn Observer> = item;
                    hub.remove(&observer);
                }
                Ok(())
            }
            _ => Err(Errno::EINVAL),
        }
    }

    /// Takes up to `max` events off the ready list.
    fn collect(&self, max: usize, out: &mut Vec<(u32, u64)>) {
        // Each ready item is looked at once per call: a level-triggered
        // item goes back on the list and must not be reported twice.
        let rounds = self.inner.lock().ready.len();
        for _ in 0..rounds {
            if out.len() >= max {
                break;
            }
            let Some(item) = self.inner.lock().ready.pop_front() else {
                break;
            };
            item.queued.store(false, Ordering::Release);
            let Some(file) = item.file.upgrade() else {
                // Its last descriptor was closed: forget it.
                self.inner
                    .lock()
                    .items
                    .retain(|_, i| !Arc::ptr_eq(i, &item));
                continue;
            };
            let (events, data) = *item.interest.lock();
            let ready = file.file.poll() & ((events & READINESS) | POLLERR | POLLHUP);
            if ready == 0 {
                continue;
            }
            out.push((ready, data));
            if events & EPOLLONESHOT != 0 {
                // Disabled until the program re-arms it with EPOLL_CTL_MOD.
                item.interest.lock().0 = EPOLLONESHOT;
            } else if events & EPOLLET == 0 {
                let mut inner = self.inner.lock();
                if !item.queued.swap(true, Ordering::AcqRel) {
                    inner.ready.push_back(item);
                }
            }
        }
    }

    /// Waits for events until `deadline`. An empty result means the time
    /// ran out.
    pub fn wait(&self, max: usize, deadline: Option<u64>) -> Result<Vec<(u32, u64)>, Errno> {
        let mut out = Vec::new();
        loop {
            self.collect(max, &mut out);
            if !out.is_empty() {
                return Ok(out);
            }
            match self
                .hub
                .wait(deadline, || !self.inner.lock().ready.is_empty())
            {
                Wake::Ready => {}
                Wake::TimedOut => return Ok(out),
                Wake::Interrupted => return Err(Errno::EINTR),
            }
        }
    }
}

impl File for Epoll {
    fn poll(&self) -> Events {
        if self.inner.lock().ready.is_empty() {
            0
        } else {
            POLLIN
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
