//! `inotify`: a program watches files and directories and reads what
//! happened to them.
//!
//! A watch is on a file of a volume, by volume and inode. The calls that
//! change names (create, remove, rename, link) tell the directory they
//! change, with the name; what happens to a file (it is opened, read,
//! written, cut, closed, its attributes change) tells the directory it is
//! in, with its name, and the file itself (`disk::Node::tell`). A folder
//! of the host tells nothing: what changes there changes on the host.
//!
//! With no watch anywhere, which is the usual case, every place that
//! tells looks at one counter and goes on.

use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::Stat;
use jk_hal::sync::SpinLock;

use super::{Events, File, POLLIN, POLLRDNORM, PollHub, wait_result};
use crate::uaccess::{self, UserIo};

pub const IN_ACCESS: u32 = 0x1;
pub const IN_MODIFY: u32 = 0x2;
pub const IN_ATTRIB: u32 = 0x4;
pub const IN_CLOSE_WRITE: u32 = 0x8;
pub const IN_CLOSE_NOWRITE: u32 = 0x10;
pub const IN_OPEN: u32 = 0x20;
pub const IN_MOVED_FROM: u32 = 0x40;
pub const IN_MOVED_TO: u32 = 0x80;
pub const IN_CREATE: u32 = 0x100;
pub const IN_DELETE: u32 = 0x200;
pub const IN_DELETE_SELF: u32 = 0x400;
pub const IN_MOVE_SELF: u32 = 0x800;
const IN_Q_OVERFLOW: u32 = 0x4000;
const IN_IGNORED: u32 = 0x8000;
pub const IN_ONLYDIR: u32 = 0x0100_0000;
pub const IN_DONT_FOLLOW: u32 = 0x0200_0000;
const IN_EXCL_UNLINK: u32 = 0x0400_0000;
const IN_MASK_CREATE: u32 = 0x1000_0000;
const IN_MASK_ADD: u32 = 0x2000_0000;
pub const IN_ISDIR: u32 = 0x4000_0000;
const IN_ONESHOT: u32 = 0x8000_0000;
const ALL_EVENTS: u32 = 0xfff;
/// The bits a watch may ask for.
const WATCH_BITS: u32 = ALL_EVENTS
    | IN_ONLYDIR
    | IN_DONT_FOLLOW
    | IN_EXCL_UNLINK
    | IN_MASK_CREATE
    | IN_MASK_ADD
    | IN_ONESHOT;

/// The most events waiting on one instance, as Linux's default
/// `max_queued_events`; past it one `IN_Q_OVERFLOW` says some were lost.
const QUEUED_MAX: usize = 16384;
/// `struct inotify_event` without its name.
const EVENT: usize = 16;

/// A watched file: its volume, by address, and its inode.
pub type Key = (usize, u32);

struct Watch {
    key: Key,
    wd: i32,
    mask: u32,
    owner: Weak<Instance>,
}

static WATCHES: SpinLock<Vec<Watch>> = SpinLock::new(Vec::new());
/// How many watches there are; zero, and nothing is looked up.
static COUNT: AtomicUsize = AtomicUsize::new(0);
static COOKIE: AtomicU32 = AtomicU32::new(1);

struct State {
    queue: VecDeque<Vec<u8>>,
    bytes: usize,
    next_wd: i32,
}

struct Instance {
    state: SpinLock<State>,
    hub: PollHub,
}

impl Instance {
    fn push(&self, wd: i32, mask: u32, cookie: u32, name: &[u8]) {
        {
            let mut state = self.state.lock();
            if state.queue.len() >= QUEUED_MAX {
                let full = state
                    .queue
                    .back()
                    .is_some_and(|e| e[4..8] == IN_Q_OVERFLOW.to_le_bytes());
                if !full {
                    let e = encode(-1, IN_Q_OVERFLOW, 0, &[]);
                    state.bytes += e.len();
                    state.queue.push_back(e);
                }
            } else {
                let e = encode(wd, mask, cookie, name);
                // The same event twice in a row is told once, as Linux
                // coalesces them.
                if state.queue.back() != Some(&e) {
                    state.bytes += e.len();
                    state.queue.push_back(e);
                }
            }
        }
        self.hub.notify();
    }
}

/// `struct inotify_event` with its name, padded with zeros to a multiple
/// of the event's own size, as Linux pads it.
fn encode(wd: i32, mask: u32, cookie: u32, name: &[u8]) -> Vec<u8> {
    let len = if name.is_empty() {
        0
    } else {
        (name.len() + 1).next_multiple_of(EVENT)
    };
    let mut e = Vec::with_capacity(EVENT + len);
    e.extend_from_slice(&wd.to_le_bytes());
    e.extend_from_slice(&mask.to_le_bytes());
    e.extend_from_slice(&cookie.to_le_bytes());
    e.extend_from_slice(&(len as u32).to_le_bytes());
    e.extend_from_slice(name);
    e.resize(EVENT + len, 0);
    e
}

/// An instance, as the program's descriptor has it.
pub struct Inotify {
    inner: Arc<Instance>,
}

impl Default for Inotify {
    fn default() -> Self {
        Self::new()
    }
}

impl Inotify {
    pub fn new() -> Inotify {
        Inotify {
            inner: Arc::new(Instance {
                state: SpinLock::new(State {
                    queue: VecDeque::new(),
                    bytes: 0,
                    next_wd: 1,
                }),
                hub: PollHub::new(),
            }),
        }
    }

    fn mine(&self, w: &Watch) -> bool {
        core::ptr::eq(w.owner.as_ptr(), Arc::as_ptr(&self.inner))
    }

    /// Watches `key` for `mask`; the same file watched again keeps its
    /// number.
    pub fn add(&self, key: Key, mask: u32, is_dir: bool) -> Result<i32, Errno> {
        if mask & !WATCH_BITS != 0
            || mask & ALL_EVENTS == 0
            || (mask & IN_MASK_CREATE != 0 && mask & IN_MASK_ADD != 0)
        {
            return Err(Errno::EINVAL);
        }
        if mask & IN_ONLYDIR != 0 && !is_dir {
            return Err(Errno::ENOTDIR);
        }
        let mut watches = WATCHES.lock();
        if let Some(w) = watches.iter_mut().find(|w| w.key == key && self.mine(w)) {
            if mask & IN_MASK_CREATE != 0 {
                return Err(Errno::EEXIST);
            }
            let keep = if mask & IN_MASK_ADD != 0 { w.mask } else { 0 };
            w.mask = keep | (mask & !(IN_MASK_ADD | IN_MASK_CREATE));
            return Ok(w.wd);
        }
        let wd = {
            let mut state = self.inner.state.lock();
            let wd = state.next_wd;
            state.next_wd = state.next_wd.checked_add(1).ok_or(Errno::ENOSPC)?;
            wd
        };
        watches.push(Watch {
            key,
            wd,
            mask: mask & !(IN_MASK_ADD | IN_MASK_CREATE),
            owner: Arc::downgrade(&self.inner),
        });
        COUNT.fetch_add(1, Ordering::Relaxed);
        Ok(wd)
    }

    /// Ends watch `wd`, which is told with `IN_IGNORED`.
    pub fn remove(&self, wd: i32) -> Result<(), Errno> {
        let mut watches = WATCHES.lock();
        let at = watches
            .iter()
            .position(|w| w.wd == wd && self.mine(w))
            .ok_or(Errno::EINVAL)?;
        watches.swap_remove(at);
        COUNT.fetch_sub(1, Ordering::Relaxed);
        drop(watches);
        self.inner.push(wd, IN_IGNORED, 0, &[]);
        Ok(())
    }
}

impl Drop for Inotify {
    fn drop(&mut self) {
        let mut watches = WATCHES.lock();
        let before = watches.len();
        watches.retain(|w| !core::ptr::eq(w.owner.as_ptr(), Arc::as_ptr(&self.inner)));
        COUNT.fetch_sub(before - watches.len(), Ordering::Relaxed);
    }
}

/// Whether anything is watched at all.
#[inline]
pub fn active() -> bool {
    COUNT.load(Ordering::Relaxed) != 0
}

/// A number that ties an `IN_MOVED_FROM` to its `IN_MOVED_TO`.
pub fn cookie() -> u32 {
    COOKIE.fetch_add(1, Ordering::Relaxed)
}

/// Tells the watches of `key` that `mask` happened, to the entry `name`
/// of it for a directory, or to itself for an empty name.
pub fn tell(key: Key, mask: u32, cookie: u32, name: &[u8]) {
    tell_if(key, mask, cookie, name, |_| true);
}

/// Tells the directory `key` that `mask` happened to the file it has, or
/// had, as `name`. One that lost its name is not told to the watches
/// that said so (`IN_EXCL_UNLINK`).
pub fn tell_parent(key: Key, mask: u32, name: &[u8], unlinked: bool) {
    tell_if(key, mask, 0, name, |watch| {
        !unlinked || watch & IN_EXCL_UNLINK == 0
    });
}

fn tell_if(key: Key, mask: u32, cookie: u32, name: &[u8], wanted: impl Fn(u32) -> bool) {
    if !active() {
        return;
    }
    let event = mask & ALL_EVENTS;
    let gone = mask & IN_DELETE_SELF != 0;
    let mut told = Vec::new();
    {
        let mut watches = WATCHES.lock();
        let mut i = 0;
        while i < watches.len() {
            let w = &watches[i];
            if w.key != key || (w.mask & event == 0 && !gone) || !wanted(w.mask) {
                i += 1;
                continue;
            }
            if let Some(owner) = w.owner.upgrade() {
                told.push((owner, w.wd, w.mask & event != 0));
            }
            // A watch of a file that is gone, or of one shot, ends.
            if gone || w.mask & IN_ONESHOT != 0 {
                watches.swap_remove(i);
                COUNT.fetch_sub(1, Ordering::Relaxed);
            } else {
                i += 1;
            }
        }
    }
    for (owner, wd, wanted) in told {
        if wanted {
            owner.push(wd, mask, cookie, name);
        }
        if gone {
            owner.push(wd, IN_IGNORED, 0, &[]);
        }
    }
}

impl File for Inotify {
    fn read(&self, io: &mut UserIo, nonblock: bool) -> Result<usize, Errno> {
        loop {
            {
                let mut state = self.inner.state.lock();
                if let Some(first) = state.queue.front() {
                    if first.len() > io.remaining() {
                        return Err(Errno::EINVAL);
                    }
                    let mut done = 0;
                    while let Some(e) = state.queue.front() {
                        if e.len() > io.remaining() {
                            break;
                        }
                        let e = state.queue.pop_front().unwrap_or_default();
                        state.bytes -= e.len();
                        // The state lock is a spin lock: the copy may
                        // fault, so it happens with the event taken out.
                        drop(state);
                        if let Err(err) = io.put(&e) {
                            return if done == 0 { Err(err) } else { Ok(done) };
                        }
                        done += e.len();
                        state = self.inner.state.lock();
                    }
                    return Ok(done);
                }
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            wait_result(
                self.inner
                    .hub
                    .wait(None, || !self.inner.state.lock().queue.is_empty()),
            )?;
        }
    }

    fn poll(&self) -> Events {
        if self.inner.state.lock().queue.is_empty() {
            0
        } else {
            POLLIN | POLLRDNORM
        }
    }

    fn hub(&self) -> Option<&PollHub> {
        Some(&self.inner.hub)
    }

    fn ioctl(&self, cmd: usize, arg: usize) -> Result<usize, Errno> {
        const FIONREAD: usize = 0x541b;
        if cmd != FIONREAD {
            return Err(Errno::ENOTTY);
        }
        let bytes = self.inner.state.lock().bytes;
        uaccess::write_u32(arg, bytes as u32)?;
        Ok(0)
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
