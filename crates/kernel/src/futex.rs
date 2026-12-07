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

/// What a futex is identified by: the address space and the address in
/// it or, in memory that processes share, the memory and the place in it.
type Key = (u64, u64);

/// The key of the futex at `addr`. A caller that says the futex is of
/// its process alone (`FUTEX_PRIVATE`) is taken at its word, and spared
/// the look at what is mapped there.
fn key_of(space: &AddressSpace, addr: usize, private: bool) -> Key {
    if private {
        (space.id(), addr as u64)
    } else {
        space.futex_key(addr)
    }
}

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
    let h = (key.1 >> 2).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ key.0.wrapping_mul(0xc2b2_ae3d_27d4_eb4f);
    (h >> 40) as usize % BUCKETS
}

fn check(addr: usize) -> Result<(), Errno> {
    if !addr.is_multiple_of(4) {
        Err(Errno::EINVAL)
    } else {
        Ok(())
    }
}

/// Sleeps while the word at `addr` is `expected`, until a wake-up that
/// matches `bitset`, until `deadline`, or until a signal.
pub fn wait(
    space: &AddressSpace,
    private: bool,
    addr: usize,
    expected: u32,
    deadline: Option<u64>,
    bitset: u32,
) -> Result<(), Errno> {
    check(addr)?;
    if bitset == 0 {
        return Err(Errno::EINVAL);
    }
    let key = key_of(space, addr, private);
    let bucket = &TABLE[bucket_of(key)];
    let me = sched::current();
    let waiter = Arc::new(Waiter {
        thread: me.clone(),
        bitset,
        woken: AtomicBool::new(false),
    });
    {
        let mut queue = bucket.lock();
        // Read under the lock: a waker that changes the word and then
        // wakes takes this lock after the change.
        if uaccess::load_u32(addr)? != expected {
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
            return leave(if deadline.is_some() {
                Errno::EINTR
            } else {
                Errno::ERESTARTSYS
            });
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

fn take_matching(
    queue: &mut Vec<(Key, Arc<Waiter>)>,
    key: Key,
    max: usize,
    bitset: u32,
    out: &mut Vec<Arc<Waiter>>,
) {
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
pub fn wake(space: &AddressSpace, private: bool, addr: usize, max: usize, bitset: u32) -> usize {
    let key = key_of(space, addr, private);
    let mut woken = Vec::new();
    take_matching(
        &mut TABLE[bucket_of(key)].lock(),
        key,
        max,
        bitset,
        &mut woken,
    );
    wake_all(woken)
}

/// Wakes up to `wake_max` waiters of `addr` and moves up to `requeue_max`
/// of the rest to wait on `addr2` instead. With `expected`, does nothing
/// and returns `EAGAIN` unless the word at `addr` has that value. Returns
/// how many were woken and how many were moved.
pub fn requeue(
    space: &AddressSpace,
    private: bool,
    addr: usize,
    wake_max: usize,
    requeue_max: usize,
    addr2: usize,
    expected: Option<u32>,
) -> Result<(usize, usize), Errno> {
    check(addr)?;
    check(addr2)?;
    let (from, to) = (key_of(space, addr, private), key_of(space, addr2, private));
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
            && uaccess::load_u32(addr)? != expected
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

/// Bits of a futex word that a robust or priority-inheriting lock uses.
const FUTEX_WAITERS: u32 = 0x8000_0000;
const FUTEX_OWNER_DIED: u32 = 0x4000_0000;
const FUTEX_TID_MASK: u32 = 0x3fff_ffff;
/// How many locks of a dying thread the kernel releases: a bound on a list
/// the application built, which may be circular.
const ROBUST_LIST_LIMIT: usize = 2048;

/// Marks the lock word at `addr` as left by a dead owner if thread `tid`
/// holds it, and wakes one thread waiting for it. `pending` is the lock
/// the thread was taking or releasing when it died.
fn release_dead_owner(space: &AddressSpace, addr: usize, tid: u32, pending: bool) {
    let Ok(mut word) = uaccess::load_u32(addr) else {
        return;
    };
    loop {
        if word & FUTEX_TID_MASK != tid {
            // Released in user space, but perhaps before the wake-up that
            // goes with it: make sure a waiter gets one.
            if pending && word & FUTEX_TID_MASK == 0 {
                wake(space, false, addr, 1, u32::MAX);
            }
            return;
        }
        let died = (word & FUTEX_WAITERS) | FUTEX_OWNER_DIED;
        match uaccess::compare_exchange_u32(addr, word, died) {
            Ok(seen) if seen == word => break,
            Ok(seen) => word = seen,
            Err(_) => return,
        }
    }
    if word & FUTEX_WAITERS != 0 {
        wake(space, false, addr, 1, u32::MAX);
    }
}

/// Releases the robust locks a dying thread still holds: walks the list
/// the thread registered with `set_robust_list` at `head` and hands each
/// lock it owns to the next waiter with `FUTEX_OWNER_DIED` set. The list
/// lives in the application's memory and is trusted for nothing: every
/// read may fail and the walk is bounded.
pub fn exit_robust_list(space: &AddressSpace, head: usize, tid: u32) {
    // struct robust_list_head { next, futex_offset, list_op_pending }.
    // The low bit of an entry marks a priority-inheriting lock.
    let (Ok(first), Ok(offset), Ok(pending)) = (
        uaccess::read_usize(head),
        uaccess::read_usize(head + 8),
        uaccess::read_usize(head + 16),
    ) else {
        return;
    };
    let pending = pending & !1;
    let mut entry = first & !1;
    for _ in 0..ROBUST_LIST_LIMIT {
        if entry == head {
            break;
        }
        // Read the link before the lock is released: its new owner may
        // unlink the entry at once.
        let next = uaccess::read_usize(entry);
        if entry != pending {
            release_dead_owner(space, entry.wrapping_add(offset), tid, false);
        }
        match next {
            Ok(next) => entry = next & !1,
            Err(_) => break,
        }
    }
    if pending != 0 {
        release_dead_owner(space, pending.wrapping_add(offset), tid, true);
    }
}
