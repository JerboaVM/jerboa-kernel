//! Futexes: the kernel half of every user-space lock.
//!
//! A waiter sleeps on an address as long as the word there still has the
//! value it expects. The check and the queueing happen under the lock of
//! the address's bucket, and a waker takes the same lock, so a wake-up
//! between the check and the sleep is never lost.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use jk_core::abi::errno::Errno;
use jk_hal::sync::SpinLock;
use jk_hal::time::now_ns;

use crate::mm::AddressSpace;
use crate::sched::{self, Thread};
use crate::uaccess;

/// What a futex is identified by: the address space and the address in it.
/// (Futexes on memory shared between processes get a key of their frame
/// when processes can share memory.)
type Key = (u64, usize);

struct Waiter {
    thread: Arc<Thread>,
    bitset: u32,
    woken: AtomicBool,
}

type Bucket = SpinLock<Vec<(Key, Arc<Waiter>)>>;

const BUCKETS: usize = 128;
static TABLE: [Bucket; BUCKETS] = [const { SpinLock::new(Vec::new()) }; BUCKETS];

fn bucket_of(key: Key) -> usize {
    // Futex words are 4-byte aligned; mix in the address space.
    let h = (key.1 as u64 >> 2).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ key.0.wrapping_mul(0xc2b2_ae3d_27d4_eb4f);
    (h >> 40) as usize % BUCKETS
}

fn check(addr: usize) -> Result<(), Errno> {
    if addr % 4 != 0 { Err(Errno::EINVAL) } else { Ok(()) }
}

/// Sleeps while the word at `addr` is `expected`, until a wake-up that
/// matches `bitset`, until `deadline`, or until a signal.
pub fn wait(space: &AddressSpace, addr: usize, expected: u32, deadline: Option<u64>, bitset: u32) -> Result<(), Errno> {
    check(addr)?;
    if bitset == 0 {
        return Err(Errno::EINVAL);
    }
    let key = (space.id(), addr);
    let bucket = &TABLE[bucket_of(key)];
    let me = sched::current();
    let waiter = Arc::new(Waiter { thread: me.clone(), bitset, woken: AtomicBool::new(false) });
    {
        let mut queue = bucket.lock();
        // Read under the lock: a waker that changes the word and then
        // wakes takes this lock after the change.
        if uaccess::read_u32(addr)? != expected {
            return Err(Errno::EAGAIN);
        }
        queue.push((key, waiter.clone()));
    }
    let leave = |error: Errno| {
        let mut queue = bucket.lock();
        match queue.iter().position(|(_, w)| Arc::ptr_eq(w, &waiter)) {
            Some(at) => {
                queue.remove(at);
                Err(error)
            }
            // A waker took this thread off the queue in the meantime: the
            // wake-up counts, or it would be lost for everyone.
            None => Ok(()),
        }
    };
    loop {
        sched::prepare_to_block();
        if waiter.woken.load(Ordering::Acquire) {
            sched::cancel_block();
            return Ok(());
        }
        if me.interrupted() {
            sched::cancel_block();
            // Without a timeout the call can simply run again after the
            // handler; with one, the caller has to work out what is left.
            return leave(if deadline.is_some() { Errno::EINTR } else { Errno::ERESTARTSYS });
        }
        if deadline.is_some_and(|d| now_ns() >= d) {
            sched::cancel_block();
            return leave(Errno::ETIMEDOUT);
        }
        let timer = deadline.map(|d| crate::time::add_wake(d, me.clone()));
        sched::schedule();
        if let Some(timer) = timer {
            crate::time::cancel(timer);
        }
    }
}

fn take_matching(queue: &mut Vec<(Key, Arc<Waiter>)>, key: Key, max: usize, bitset: u32, out: &mut Vec<Arc<Waiter>>) {
    let mut i = 0;
    while i < queue.len() && out.len() < max {
        if queue[i].0 == key && queue[i].1.bitset & bitset != 0 {
            out.push(queue.remove(i).1);
        } else {
            i += 1;
        }
    }
}

fn wake_all(woken: Vec<Arc<Waiter>>) -> usize {
    for waiter in &woken {
        waiter.woken.store(true, Ordering::Release);
        sched::wake(&waiter.thread);
    }
    woken.len()
}

/// Wakes up to `max` threads waiting on `addr` whose bit set intersects
/// `bitset`, in the order they went to sleep. Returns how many.
pub fn wake(space: &AddressSpace, addr: usize, max: usize, bitset: u32) -> usize {
    let key = (space.id(), addr);
    let mut woken = Vec::new();
    take_matching(&mut TABLE[bucket_of(key)].lock(), key, max, bitset, &mut woken);
    wake_all(woken)
}

/// Wakes up to `wake_max` waiters of `addr` and moves up to `requeue_max`
/// of the rest to wait on `addr2` instead. With `expected`, does nothing
/// and returns `EAGAIN` unless the word at `addr` has that value. Returns
/// how many were woken and how many were moved.
pub fn requeue(
    space: &AddressSpace,
    addr: usize,
    wake_max: usize,
    requeue_max: usize,
    addr2: usize,
    expected: Option<u32>,
) -> Result<(usize, usize), Errno> {
    check(addr)?;
    check(addr2)?;
    let (from, to) = ((space.id(), addr), (space.id(), addr2));
    let (a, b) = (bucket_of(from), bucket_of(to));
    let mut woken = Vec::new();
    let mut moved = 0;
    {
        // Two buckets are always locked in index order.
        let (mut first, mut second) = if a == b {
            (TABLE[a].lock(), None)
        } else if a < b {
            let first = TABLE[a].lock();
            (first, Some(TABLE[b].lock()))
        } else {
            let second = TABLE[b].lock();
            (TABLE[a].lock(), Some(second))
        };
        if let Some(expected) = expected
            && uaccess::read_u32(addr)? != expected
        {
            return Err(Errno::EAGAIN);
        }
        take_matching(&mut first, from, wake_max, u32::MAX, &mut woken);
        let mut i = 0;
        while i < first.len() && moved < requeue_max {
            if first[i].0 != from {
                i += 1;
                continue;
            }
            match &mut second {
                Some(second) => {
                    let (_, waiter) = first.remove(i);
                    second.push((to, waiter));
                }
                None => {
                    first[i].0 = to;
                    i += 1;
                }
            }
            moved += 1;
        }
    }
    Ok((wake_all(woken), moved))
}
