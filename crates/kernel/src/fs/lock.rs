//! File locks: `flock` and the record locks of `fcntl`.
//!
//! What is held and whether a request can be granted is decided in
//! `jk_core::filelock`, per file. Here are the files that have locks, the
//! threads that wait for one, and the moments locks go away without being
//! asked: an open file that is closed for the last time, a process that
//! closes any descriptor of a file it holds record locks on, a process
//! that ends.
//!
//! A program that takes no locks pays one load of [`FILES`] when it closes
//! a descriptor.
//!
//! A file in a folder of the host is known by the number the server gave
//! with it. Its locks are the machine's own: the host does not see them.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::filelock::{Locks, Owner, Range, Refused};

use super::share::ShareFile;
use super::{File, OpenFile};
use jk_hal::sync::SpinLock;

use crate::sched::wait::WaitQueue;

/// A file, for as long as somebody has it open: its volume and number, or
/// where the object is.
type Key = (usize, u64);

static TABLE: SpinLock<BTreeMap<Key, Locks>> = SpinLock::new(BTreeMap::new());
/// How many files have locks. Zero is the usual answer, and then nothing
/// here needs the table.
static FILES: AtomicUsize = AtomicUsize::new(0);
/// Everybody who waits for a lock, on whatever file: they are few, and a
/// lock given up is rare enough to wake them all.
static WAITERS: WaitQueue = WaitQueue::new();

fn key(file: &Arc<dyn File>) -> Key {
    match file.node() {
        Some(node) => (Arc::as_ptr(&node.vol) as usize, u64::from(node.ino)),
        None if let Some(shared) = file.as_any().downcast_ref::<ShareFile>() => {
            (Arc::as_ptr(shared.share()) as usize, shared.number())
        }
        None => (Arc::as_ptr(file).cast::<()>() as usize, u64::MAX),
    }
}

/// The name of an open file as an owner of locks.
pub fn description(open: &OpenFile) -> u64 {
    core::ptr::from_ref(open) as u64
}

/// Runs `f` on the locks of a file, which exist from the first lock to
/// the last.
fn with<T>(key: Key, f: impl FnOnce(&mut Locks) -> T) -> T {
    let mut table = TABLE.lock();
    let locks = table.entry(key).or_default();
    let out = f(locks);
    if locks.is_empty() {
        table.remove(&key);
    }
    FILES.store(table.len(), Ordering::Release);
    out
}

/// Tries until it is done, or once if `wait` is not set.
fn until(wait: bool, mut attempt: impl FnMut() -> Result<bool, Errno>) -> Result<(), Errno> {
    if !wait {
        return if attempt()? {
            Ok(())
        } else {
            Err(Errno::EAGAIN)
        };
    }
    let mut outcome = None;
    WAITERS.wait(None, true, || {
        outcome = match attempt() {
            Ok(true) => Some(Ok(())),
            Ok(false) => None,
            Err(e) => Some(Err(e)),
        };
        outcome.is_some()
    });
    // No outcome: a signal ended the wait.
    outcome.unwrap_or(Err(Errno::ERESTARTSYS))
}

/// Whether any file has a lock: when none has, closing a descriptor has
/// nothing to look up.
pub fn any() -> bool {
    FILES.load(Ordering::Acquire) != 0
}

/// `flock`: takes, changes or gives up the lock of an open file on its
/// whole file.
pub fn flock(open: &Arc<OpenFile>, mode: Option<bool>, wait: bool) -> Result<(), Errno> {
    let (key, who) = (key(&open.file), description(open));
    let result = until(wait, || Ok(with(key, |l| l.flock(who, mode))));
    // Giving up, and changing to a lock that shares, lets others in; so
    // does a change that failed, which gave up what was held.
    WAITERS.wake_all();
    result
}

/// `F_SETLK` and its relatives: sets or removes a record lock.
pub fn set(
    open: &Arc<OpenFile>,
    owner: Owner,
    (start, end): (u64, u64),
    mode: Option<bool>,
    wait: bool,
) -> Result<(), Errno> {
    let key = key(&open.file);
    let result = until(wait, || {
        match with(key, |l| l.set(owner, start, end, mode)) {
            Ok(()) => Ok(true),
            Err(Refused::Held(_)) => Ok(false),
            Err(Refused::Full) => Err(Errno::ENOLCK),
        }
    });
    if result.is_ok() {
        // Whatever the owner held there before may be free now.
        WAITERS.wake_all();
    }
    result
}

/// `F_GETLK`: the lock that would stand in the way.
pub fn conflict(
    open: &Arc<OpenFile>,
    owner: Owner,
    (start, end): (u64, u64),
    exclusive: bool,
) -> Option<Range> {
    if FILES.load(Ordering::Acquire) == 0 {
        return None;
    }
    TABLE
        .lock()
        .get(&key(&open.file))
        .and_then(|l| l.conflict(owner, start, end, exclusive))
}

/// An open file is gone: the last descriptor of it, in the last process.
pub fn closed(open: &OpenFile) {
    if FILES.load(Ordering::Acquire) == 0 {
        return;
    }
    if with(key(&open.file), |l| {
        l.release_description(description(open))
    }) {
        WAITERS.wake_all();
    }
}

/// A process closed a descriptor of `file`: its record locks on the file
/// go, whichever descriptor they were taken through. That is the rule,
/// and programs that keep locks know to close nothing of the file.
pub fn closed_by(pid: u32, file: &Arc<dyn File>) {
    if FILES.load(Ordering::Acquire) == 0 {
        return;
    }
    if with(key(file), |l| l.release(Owner::Process(pid))) {
        WAITERS.wake_all();
    }
}

/// A process ended: so did its record locks, on every file.
pub fn process_gone(pid: u32) {
    if FILES.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut released = false;
    {
        let mut table = TABLE.lock();
        table.retain(|_, l| {
            released |= l.release(Owner::Process(pid));
            !l.is_empty()
        });
        FILES.store(table.len(), Ordering::Release);
    }
    if released {
        WAITERS.wake_all();
    }
}
