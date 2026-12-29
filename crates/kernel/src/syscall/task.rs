//! Threads, identity, limits and what the system says about itself.

use alloc::sync::Arc;
use core::sync::atomic::Ordering;

use jk_core::abi::errno::Errno;
use jk_hal::TrapFrame;
use jk_hal::time::now_ns;

use super::{Caller, SysResult};
use crate::process::{self, Limits, Process, Which};
use crate::sched::{self, Spawn};
use crate::signal::SIGCHLD;
use crate::uaccess::{self, put_u32, put_u64};
use crate::{arch, futex, mm, report, time};

/// The signal the parent gets when the child ends.
const CSIGNAL: usize = 0xff;
const CLONE_VM: usize = 0x100;
const CLONE_SIGHAND: usize = 0x800;
const CLONE_THREAD: usize = 0x1_0000;
const CLONE_SETTLS: usize = 0x8_0000;
const CLONE_PARENT_SETTID: usize = 0x10_0000;
const CLONE_CHILD_CLEARTID: usize = 0x20_0000;
const CLONE_CHILD_SETTID: usize = 0x100_0000;

/// `clone`: a new thread of the calling process or, with the capability,
/// a copy of the process (`fork`).
pub fn clone(c: &Caller, frame: &TrapFrame, a: [usize; 6]) -> SysResult {
    let (flags, stack, parent_tid) = (a[0], a[1], a[2]);
    // The last two arguments come in a different order on each architecture.
    #[cfg(target_arch = "x86_64")]
    let (child_tid, tls) = (a[3], a[4]);
    #[cfg(any(target_arch = "aarch64", target_family = "wasm"))]
    let (tls, child_tid) = (a[3], a[4]);

    let thread_flags = CLONE_VM | CLONE_THREAD | CLONE_SIGHAND;
    let thread = flags & thread_flags == thread_flags;
    if !thread {
        // A copy of the process shares nothing with it. Anything in
        // between (`vfork`, a thread group of its own on shared memory,
        // namespaces) is for a program about to `exec`, which there is
        // none of.
        const FORK: usize = CSIGNAL
            | CLONE_SETTLS
            | CLONE_PARENT_SETTID
            | CLONE_CHILD_CLEARTID
            | CLONE_CHILD_SETTID;
        if !process::fork_allowed() || flags & !FORK != 0 {
            static REPORTED: core::sync::atomic::AtomicBool =
                core::sync::atomic::AtomicBool::new(false);
            if !REPORTED.swap(true, Ordering::Relaxed) {
                report!(
                    crate::log::WARNING,
                    "{} (pid {}): clone({flags:#x}) asks for a new process, which {}",
                    c.process.name,
                    c.process.pid,
                    if process::fork_allowed() {
                        "this kernel only makes as a copy that shares nothing (fork)"
                    } else {
                        "needs the fork capability of the image"
                    }
                );
            }
            return Err(Errno::ENOSYS);
        }
    }
    if tls >= jk_hal::addr::USER_END {
        return Err(Errno::EINVAL);
    }

    let tid = sched::new_tid();
    let mut child = frame.clone();
    child.set_return(0);
    if stack != 0 {
        child.set_sp(stack);
    }
    if flags & CLONE_PARENT_SETTID != 0 {
        uaccess::write_u32(parent_tid, tid)?;
    }
    let clear_tid = if flags & CLONE_CHILD_CLEARTID != 0 {
        child_tid
    } else {
        0
    };
    let (mask, altstack) = {
        let signals = c.thread.user.signals.lock();
        (signals.mask, signals.altstack)
    };
    let process = if thread {
        // The address space is shared, so the parent can store the
        // identifier for both before the child exists.
        if flags & CLONE_CHILD_SETTID != 0 {
            uaccess::write_u32(child_tid, tid)?;
        }
        c.process.clone()
    } else {
        let exit_signal = (flags & CSIGNAL) as u8;
        if usize::from(exit_signal) > crate::signal::NSIG {
            return Err(Errno::EINVAL);
        }
        let space = c.process.space.fork().ok_or(Errno::ENOMEM)?;
        c.process.fork(tid, space, exit_signal)?
    };
    let set_tid = (!thread && flags & CLONE_CHILD_SETTID != 0).then_some(child_tid);
    let spawned = sched::spawn(
        Spawn {
            name: &c.thread.name,
            process: Some((process.clone(), tid)),
            tls: (flags & CLONE_SETTLS != 0).then_some(tls),
            inherit: true,
        },
        move || {
            // Set here, by the thread itself before it can do anything
            // else: nobody can see the thread without them.
            let me = sched::current();
            me.user.clear_tid.store(clear_tid, Ordering::Release);
            {
                let mut signals = me.user.signals.lock();
                signals.mask = mask;
                if !thread {
                    // A copy of the process runs on a copy of the stack
                    // its handlers were given.
                    signals.altstack = altstack;
                }
            }
            drop(me);
            if let Some(addr) = set_tid {
                // In the copy's own memory, which is the one loaded now.
                // A bad address is the program's loss, as on Linux.
                let _ = uaccess::write_u32(addr, tid);
            }
            jk_hal::thread::enter_user(&child)
        },
    );
    match spawned {
        Some(_) => Ok(tid as usize),
        None if thread => Err(Errno::EAGAIN),
        None => {
            // No thread ever ran in it: it goes as if it had not been.
            process.abandon();
            Err(Errno::EAGAIN)
        }
    }
}

const WNOHANG: usize = 1;
const WUNTRACED: usize = 2;
const WEXITED: usize = 4;
const WCONTINUED: usize = 8;
const WNOWAIT: usize = 0x0100_0000;
/// Which kinds of child to wait for (`__WNOTHREAD`, `__WALL`, `__WCLONE`):
/// every child here is of the one kind there is.
const WKINDS: usize = 0xe000_0000;

fn rusage_bytes(ns: u64) -> [u8; 144] {
    // `struct rusage`: user time, system time, then fourteen longs.
    let mut out = [0u8; 144];
    put_u64(&mut out, 0, ns / 1_000_000_000);
    put_u64(&mut out, 8, ns % 1_000_000_000 / 1000);
    out
}

pub fn wait4(c: &Caller, pid: i32, status: usize, options: usize, usage: usize) -> SysResult {
    if options & !(WNOHANG | WUNTRACED | WCONTINUED | WKINDS) != 0 {
        return Err(Errno::EINVAL);
    }
    let which = match pid {
        -1 => Which::Any,
        0 => Which::Group(c.process.pgid.load(Ordering::Relaxed)),
        pid if pid > 0 => Which::Pid(pid as u32),
        pid => Which::Group(pid.unsigned_abs()),
    };
    let Some(ended) = c.process.wait_child(which, options & WNOHANG != 0, false)? else {
        return Ok(0);
    };
    if status != 0 {
        uaccess::write_u32(status, ended.status() as u32)?;
    }
    if usage != 0 {
        uaccess::write(usage, &rusage_bytes(ended.cpu_ns))?;
    }
    Ok(ended.pid as usize)
}

pub fn waitid(
    c: &Caller,
    kind: usize,
    id: usize,
    info: usize,
    options: usize,
    usage: usize,
) -> SysResult {
    const P_ALL: usize = 0;
    const P_PID: usize = 1;
    const P_PGID: usize = 2;
    const P_PIDFD: usize = 3;
    if options & !(WNOHANG | WUNTRACED | WEXITED | WCONTINUED | WNOWAIT | WKINDS) != 0
        || options & (WEXITED | WUNTRACED | WCONTINUED) == 0
    {
        return Err(Errno::EINVAL);
    }
    let id = if kind == P_PIDFD {
        super::sig::pidfd_pid(c, id)?.pid
    } else {
        u32::try_from(id).map_err(|_| Errno::EINVAL)?
    };
    let which = match kind {
        P_PIDFD => Which::Pid(id),
        P_ALL => Which::Any,
        P_PID => Which::Pid(id),
        P_PGID if id == 0 => Which::Group(c.process.pgid.load(Ordering::Relaxed)),
        P_PGID => Which::Group(id),
        _ => return Err(Errno::EINVAL),
    };
    if options & WEXITED == 0 {
        // Stopped or continued children only: there are never any. With
        // children it is a wait that nothing ends but a signal.
        c.process.wait_child(which, true, true)?;
        if options & WNOHANG == 0 {
            crate::signal::suspend(None);
            return Err(Errno::ERESTARTSYS);
        }
        if info != 0 {
            uaccess::write(info, &[0u8; 128])?;
        }
        return Ok(0);
    }
    let ended = c
        .process
        .wait_child(which, options & WNOHANG != 0, options & WNOWAIT != 0)?;
    if info != 0 {
        let bytes = match &ended {
            Some(ended) => {
                crate::signal::SigInfo::child(SIGCHLD, ended.pid, ended.code, ended.killed_by)
                    .to_bytes()
            }
            // Nothing yet: `si_pid` of zero says so.
            None => [0u8; 128],
        };
        uaccess::write(info, &bytes)?;
    }
    if usage != 0
        && let Some(ended) = &ended
    {
        uaccess::write(usage, &rusage_bytes(ended.cpu_ns))?;
    }
    Ok(0)
}

const FUTEX_WAIT: usize = 0;
const FUTEX_WAKE: usize = 1;
const FUTEX_REQUEUE: usize = 3;
const FUTEX_CMP_REQUEUE: usize = 4;
const FUTEX_WAIT_BITSET: usize = 9;
const FUTEX_WAKE_BITSET: usize = 10;
const FUTEX_PRIVATE: usize = 128;
const FUTEX_CLOCK_REALTIME: usize = 256;

pub fn futex(c: &Caller, a: [usize; 6]) -> SysResult {
    let (addr, op, val, timeout, addr2, val3) = (a[0], a[1], a[2] as u32, a[3], a[4], a[5] as u32);
    let space = &c.process.space;
    let private = op & FUTEX_PRIVATE != 0;
    // Counts are C ints; a negative one means "all".
    let count = |v: usize| {
        if (v as i32) < 0 {
            usize::MAX
        } else {
            v as u32 as usize
        }
    };
    match op & !(FUTEX_PRIVATE | FUTEX_CLOCK_REALTIME) {
        FUTEX_WAIT => {
            // A relative timeout.
            let deadline = if timeout == 0 {
                None
            } else {
                Some(now_ns().saturating_add(uaccess::read_timespec(timeout)?))
            };
            futex::wait(space, private, addr, val, deadline, u32::MAX).map(|()| 0)
        }
        FUTEX_WAIT_BITSET => {
            // An absolute timeout, on the monotonic clock unless the flag
            // says the wall clock.
            let deadline = if timeout == 0 {
                None
            } else {
                let at = uaccess::read_timespec(timeout)?;
                Some(if op & FUTEX_CLOCK_REALTIME != 0 {
                    at.saturating_sub(time::realtime_offset())
                } else {
                    at
                })
            };
            futex::wait(space, private, addr, val, deadline, val3).map(|()| 0)
        }
        FUTEX_WAKE => Ok(futex::wake(space, private, addr, count(a[2]), u32::MAX)),
        FUTEX_WAKE_BITSET if val3 == 0 => Err(Errno::EINVAL),
        FUTEX_WAKE_BITSET => Ok(futex::wake(space, private, addr, count(a[2]), val3)),
        FUTEX_REQUEUE => futex::requeue(
            space,
            private,
            addr,
            count(a[2]),
            count(timeout),
            addr2,
            None,
        )
        .map(|(woken, _)| woken),
        FUTEX_CMP_REQUEUE => futex::requeue(
            space,
            private,
            addr,
            count(a[2]),
            count(timeout),
            addr2,
            Some(val3),
        )
        .map(|(woken, moved)| woken + moved),
        _ => Err(Errno::ENOSYS),
    }
}

pub fn set_robust_list(c: &Caller, head: usize, len: usize) -> SysResult {
    // The size of `struct robust_list_head`.
    if len != 24 {
        return Err(Errno::EINVAL);
    }
    c.thread.user.robust_list.store(head, Ordering::Release);
    Ok(0)
}

pub fn get_robust_list(c: &Caller, pid: usize, head: usize, len: usize) -> SysResult {
    if pid != 0 && pid != c.thread.tid as usize {
        return Err(Errno::ESRCH);
    }
    uaccess::write_u64(
        head,
        c.thread.user.robust_list.load(Ordering::Acquire) as u64,
    )?;
    uaccess::write_u64(len, 24)?;
    Ok(0)
}

/// `getresuid`, `getresgid`: the real, the effective and the saved one.
pub fn getres(c: &Caller, group: bool, real: usize, effective: usize, saved: usize) -> SysResult {
    let ids = {
        let creds = c.process.creds.lock();
        if group { creds.gid } else { creds.uid }
    };
    for (addr, id) in [real, effective, saved].into_iter().zip(ids) {
        uaccess::write_u32(addr, id)?;
    }
    Ok(0)
}

/// `setuid`, `setgid`: root becomes `id` for good; anybody else may go
/// back and forth between its real and its saved one.
pub fn setid(c: &Caller, group: bool, id: usize) -> SysResult {
    let id = id as u32;
    let mut creds = c.process.creds.lock();
    let root = creds.uid[1] == 0;
    let ids = if group {
        &mut creds.gid
    } else {
        &mut creds.uid
    };
    if root {
        *ids = [id; 3];
    } else if id == ids[0] || id == ids[2] {
        ids[1] = id;
    } else {
        return Err(Errno::EPERM);
    }
    Ok(0)
}

/// `setresuid`, `setresgid` and, as a `pair` with no saved one given,
/// `setreuid` and `setregid`: each is set, or left as it is for -1.
/// Anybody but root may only choose among the three it has.
pub fn setres(c: &Caller, group: bool, new: [usize; 3], pair: bool) -> SysResult {
    const KEEP: u32 = u32::MAX;
    let new = new.map(|id| id as u32);
    let mut creds = c.process.creds.lock();
    let root = creds.uid[1] == 0;
    let ids = if group {
        &mut creds.gid
    } else {
        &mut creds.uid
    };
    let mut next = *ids;
    for (slot, id) in next.iter_mut().zip(new) {
        if id == KEEP {
            continue;
        }
        if !root && !ids.contains(&id) {
            return Err(Errno::EPERM);
        }
        *slot = id;
    }
    // The saved one follows the effective one when the real one is set
    // or the effective one becomes something the real one was not.
    if pair && (new[0] != KEEP || (new[1] != KEEP && next[1] != ids[0])) {
        next[2] = next[1];
    }
    *ids = next;
    Ok(0)
}

pub fn getgroups(c: &Caller, size: usize, list: usize) -> SysResult {
    let groups = c.process.creds.lock().groups.clone();
    if size == 0 {
        return Ok(groups.len());
    }
    if size < groups.len() {
        return Err(Errno::EINVAL);
    }
    for (i, group) in groups.iter().enumerate() {
        uaccess::write_u32(list + i * 4, *group)?;
    }
    Ok(groups.len())
}

pub fn setgroups(c: &Caller, count: usize, list: usize) -> SysResult {
    if count > process::MAX_GROUPS {
        return Err(Errno::EINVAL);
    }
    if c.process.creds.lock().uid[1] != 0 {
        return Err(Errno::EPERM);
    }
    let mut groups = alloc::vec::Vec::with_capacity(count);
    for i in 0..count {
        groups.push(uaccess::read_u32(list + i * 4)?);
    }
    c.process.creds.lock().groups = groups;
    Ok(0)
}

/// The process a call names: the caller for 0.
fn named(c: &Caller, pid: usize) -> Result<alloc::sync::Arc<process::Process>, Errno> {
    if pid == 0 || pid == c.process.pid as usize {
        return Ok(c.process.clone());
    }
    u32::try_from(pid)
        .ok()
        .and_then(process::find)
        .ok_or(Errno::ESRCH)
}

/// `getpgid`, `getsid`, `getpgrp`.
pub fn group_of(c: &Caller, pid: usize, session: bool) -> SysResult {
    let process = named(c, pid)?;
    let id = if session { &process.sid } else { &process.pgid };
    Ok(id.load(Ordering::Relaxed) as usize)
}

/// `setsid`: the caller starts a session and a group of its own.
pub fn setsid(c: &Caller) -> SysResult {
    let pid = c.process.pid;
    // Not for who leads a group: its members would be left in a group
    // of another session. The application as it starts leads one.
    if process::all()
        .iter()
        .any(|p| p.pgid.load(Ordering::Relaxed) == pid)
    {
        return Err(Errno::EPERM);
    }
    c.process.sid.store(pid, Ordering::Relaxed);
    c.process.pgid.store(pid, Ordering::Relaxed);
    Ok(pid as usize)
}

/// `setpgid`: moves the caller or a child of it to a group of its
/// session, or to a new one of its own.
pub fn setpgid(c: &Caller, pid: usize, pgid: usize) -> SysResult {
    let target = named(c, pid)?;
    let own = alloc::sync::Arc::ptr_eq(&target, c.process);
    if !own
        && !target
            .parent()
            .is_some_and(|p| alloc::sync::Arc::ptr_eq(&p, c.process))
    {
        return Err(Errno::ESRCH);
    }
    let pgid = if pgid == 0 {
        target.pid
    } else {
        u32::try_from(pgid).map_err(|_| Errno::EINVAL)?
    };
    let session = c.process.sid.load(Ordering::Relaxed);
    if target.sid.load(Ordering::Relaxed) != session
        || target.sid.load(Ordering::Relaxed) == target.pid
    {
        // In another session, or the leader of this one.
        return Err(Errno::EPERM);
    }
    if pgid != target.pid
        && !process::all().iter().any(|p| {
            p.pgid.load(Ordering::Relaxed) == pgid && p.sid.load(Ordering::Relaxed) == session
        })
    {
        return Err(Errno::EPERM);
    }
    target.pgid.store(pgid, Ordering::Relaxed);
    Ok(0)
}

#[cfg(target_arch = "x86_64")]
pub fn arch_prctl(code: usize, value: usize) -> SysResult {
    const ARCH_SET_FS: usize = 0x1002;
    const ARCH_GET_FS: usize = 0x1003;
    match code {
        ARCH_SET_FS if value < jk_hal::addr::USER_END => {
            jk_hal::thread::set_current_tls(value);
            Ok(0)
        }
        ARCH_SET_FS => Err(Errno::EPERM),
        ARCH_GET_FS => {
            uaccess::write_u64(value, jk_hal::thread::current_tls() as u64)?;
            Ok(0)
        }
        _ => Err(Errno::EINVAL),
    }
}

#[cfg(not(target_arch = "x86_64"))]
pub fn arch_prctl(_code: usize, _value: usize) -> SysResult {
    Err(Errno::ENOSYS)
}

pub fn prctl(c: &Caller, option: usize, arg: usize) -> SysResult {
    const PR_SET_PDEATHSIG: usize = 1;
    const PR_GET_PDEATHSIG: usize = 2;
    const PR_GET_DUMPABLE: usize = 3;
    const PR_SET_DUMPABLE: usize = 4;
    const PR_SET_NAME: usize = 15;
    const PR_GET_NAME: usize = 16;
    const PR_SET_NO_NEW_PRIVS: usize = 38;
    const PR_GET_NO_NEW_PRIVS: usize = 39;
    match option {
        PR_SET_NAME => {
            let name = uaccess::read_cstr(arg, 4096)?;
            let mut comm = [0u8; 16];
            let n = name.len().min(15);
            comm[..n].copy_from_slice(&name[..n]);
            *c.thread.user.comm.lock() = comm;
            Ok(0)
        }
        PR_GET_NAME => {
            let mut comm = *c.thread.user.comm.lock();
            if comm[0] == 0 {
                let name = c.thread.name.as_bytes();
                let n = name.len().min(15);
                comm[..n].copy_from_slice(&name[..n]);
            }
            uaccess::write(arg, &comm)?;
            Ok(0)
        }
        PR_SET_PDEATHSIG => {
            if arg > crate::signal::NSIG {
                return Err(Errno::EINVAL);
            }
            c.process
                .parent_death_signal
                .store(arg as u8, Ordering::Relaxed);
            Ok(0)
        }
        PR_GET_PDEATHSIG => {
            let sig = c.process.parent_death_signal.load(Ordering::Relaxed);
            uaccess::write_u32(arg, u32::from(sig))?;
            Ok(0)
        }
        // There is nothing to dump to and no privilege to gain: these
        // are true as they stand.
        PR_SET_DUMPABLE | PR_SET_NO_NEW_PRIVS => Ok(0),
        PR_GET_DUMPABLE => Ok(0),
        PR_GET_NO_NEW_PRIVS => Ok(1),
        _ => Err(Errno::EINVAL),
    }
}

/// `prlimit64`, and `getrlimit` and `setrlimit` by way of it: reports the
/// limit of `resource` to `old` and sets it from `new`, where given.
pub fn prlimit(c: &Caller, pid: usize, resource: usize, new: usize, old: usize) -> SysResult {
    if pid != 0 && pid != c.process.pid as usize {
        return Err(Errno::ESRCH);
    }
    if resource >= Limits::COUNT {
        return Err(Errno::EINVAL);
    }
    let was = c.process.limits.get(resource);
    if new != 0 {
        let raw = uaccess::read::<16>(new)?;
        let (soft, hard) = (uaccess::get_u64(&raw, 0), uaccess::get_u64(&raw, 8));
        if soft > hard {
            return Err(Errno::EINVAL);
        }
        if resource == Limits::NOFILE {
            if hard > crate::fs::MAX_FDS as u64 {
                return Err(Errno::EPERM);
            }
            c.process.files.set_limit(soft as usize);
        }
        c.process.limits.set(resource, (soft, hard));
    }
    if old != 0 {
        let mut out = [0u8; 16];
        put_u64(&mut out, 0, was.0);
        put_u64(&mut out, 8, was.1);
        uaccess::write(old, &out)?;
    }
    Ok(0)
}

fn target_exists(c: &Caller, pid: usize) -> Result<(), Errno> {
    if pid == 0
        || c.process.thread(pid as u32).is_some()
        || u32::try_from(pid).is_ok_and(|tid| sched::find(tid).is_some_and(|t| t.process.is_some()))
    {
        Ok(())
    } else {
        Err(Errno::ESRCH)
    }
}

pub fn sched_getaffinity(c: &Caller, pid: usize, len: usize, mask: usize) -> SysResult {
    target_exists(c, pid)?;
    // The kernel's mask is one word; the buffer must hold whole words.
    if len < 8 || !len.is_multiple_of(8) {
        return Err(Errno::EINVAL);
    }
    let cpus = jk_hal::cpu::online();
    let bits: u64 = if cpus >= 64 {
        u64::MAX
    } else {
        (1 << cpus) - 1
    };
    uaccess::write_u64(mask, bits)?;
    Ok(8)
}

pub fn sched_setaffinity(c: &Caller, pid: usize) -> SysResult {
    target_exists(c, pid)?;
    Ok(0)
}

const SCHED_OTHER: u32 = 0;
const SCHED_FIFO: u32 = 1;
const SCHED_RR: u32 = 2;
const SCHED_BATCH: u32 = 3;
const SCHED_IDLE: u32 = 5;
use crate::process::SCHED_RESET_ON_FORK;

/// The process `pid` names for the scheduling calls: the caller's for 0.
fn sched_target(c: &Caller, pid: usize) -> Result<Arc<Process>, Errno> {
    if (pid as isize) < 0 {
        return Err(Errno::EINVAL);
    }
    if pid == 0 {
        return Ok(c.process.clone());
    }
    u32::try_from(pid)
        .ok()
        .and_then(sched::find)
        .and_then(|t| t.process.clone())
        .ok_or(Errno::ESRCH)
}

/// The priorities `policy` takes.
fn priorities(policy: usize) -> Result<(i32, i32), Errno> {
    match u32::try_from(policy).map_err(|_| Errno::EINVAL)? {
        SCHED_FIFO | SCHED_RR => Ok((1, 99)),
        SCHED_OTHER | SCHED_BATCH | SCHED_IDLE => Ok((0, 0)),
        _ => Err(Errno::EINVAL),
    }
}

pub fn sched_get_priority_max(policy: usize) -> SysResult {
    Ok(priorities(policy)?.1 as usize)
}

pub fn sched_get_priority_min(policy: usize) -> SysResult {
    Ok(priorities(policy)?.0 as usize)
}

/// Keeps `policy` and the priority at `param` for `pid`, after the checks
/// Linux makes; nothing is scheduled differently. `None` keeps the policy
/// the process has (`sched_setparam`).
pub fn sched_set(c: &Caller, pid: usize, policy: Option<usize>, param: usize) -> SysResult {
    if param == 0 {
        return Err(Errno::EINVAL);
    }
    let process = sched_target(c, pid)?;
    let policy = match policy {
        Some(p) => u32::try_from(p).map_err(|_| Errno::EINVAL)?,
        None => (process.sched.load(Ordering::Relaxed) >> 32) as u32,
    };
    let (low, high) = priorities((policy & !SCHED_RESET_ON_FORK) as usize)?;
    let priority = uaccess::read_u32(param)? as i32;
    if !(low..=high).contains(&priority) {
        return Err(Errno::EINVAL);
    }
    process.sched.store(
        (u64::from(policy) << 32) | u64::from(priority as u32),
        Ordering::Relaxed,
    );
    Ok(0)
}

pub fn sched_getscheduler(c: &Caller, pid: usize) -> SysResult {
    Ok((sched_target(c, pid)?.sched.load(Ordering::Relaxed) >> 32) as usize)
}

pub fn sched_getparam(c: &Caller, pid: usize, param: usize) -> SysResult {
    if param == 0 {
        return Err(Errno::EINVAL);
    }
    let priority = sched_target(c, pid)?.sched.load(Ordering::Relaxed) as u32;
    uaccess::write_u32(param, priority)?;
    Ok(0)
}

const PRIO_PROCESS: usize = 0;
const PRIO_PGRP: usize = 1;
const PRIO_USER: usize = 2;

/// The process `getpriority` and `setpriority` act on. A group or a user
/// is the caller's process: that is everything the VM runs unless it
/// forks, and a forked copy keeps its own value.
fn priority_target(c: &Caller, which: usize, who: usize) -> Result<Arc<Process>, Errno> {
    match which {
        PRIO_PROCESS => sched_target(c, who).map_err(|_| Errno::ESRCH),
        PRIO_PGRP | PRIO_USER => Ok(c.process.clone()),
        _ => Err(Errno::EINVAL),
    }
}

/// The system call returns 20 minus the nice value, so that no answer
/// is negative; the C library turns it back.
pub fn getpriority(c: &Caller, which: usize, who: usize) -> SysResult {
    let nice = priority_target(c, which, who)?.nice.load(Ordering::Relaxed);
    Ok((20 - nice) as usize)
}

pub fn setpriority(c: &Caller, which: usize, who: usize, nice: usize) -> SysResult {
    let process = priority_target(c, which, who)?;
    process
        .nice
        .store((nice as i32).clamp(-20, 19), Ordering::Relaxed);
    Ok(0)
}

pub fn getcpu(cpu: usize, node: usize) -> SysResult {
    if cpu != 0 {
        uaccess::write_u32(cpu, jk_hal::cpu::id() as u32)?;
    }
    if node != 0 {
        uaccess::write_u32(node, 0)?;
    }
    Ok(0)
}

pub fn getrusage(c: &Caller, who: i32, usage: usize) -> SysResult {
    const RUSAGE_SELF: i32 = 0;
    const RUSAGE_CHILDREN: i32 = -1;
    const RUSAGE_THREAD: i32 = 1;
    let ns = match who {
        RUSAGE_SELF => c.process.cpu_time(),
        RUSAGE_THREAD => c.thread.cpu_time(),
        RUSAGE_CHILDREN => c.process.children_cpu_ns.load(Ordering::Relaxed),
        _ => return Err(Errno::EINVAL),
    };
    uaccess::write(usage, &rusage_bytes(ns))?;
    Ok(0)
}

/// Clock ticks per second, as `AT_CLKTCK` announces.
const HZ: u64 = 100;

pub fn times(c: &Caller, buf: usize) -> SysResult {
    if buf != 0 {
        // user, system, children's user, children's system.
        let mut out = [0u8; 32];
        put_u64(&mut out, 0, c.process.cpu_time() * HZ / 1_000_000_000);
        let children = c.process.children_cpu_ns.load(Ordering::Relaxed);
        put_u64(&mut out, 16, children * HZ / 1_000_000_000);
        uaccess::write(buf, &out)?;
    }
    Ok((now_ns() * HZ / 1_000_000_000) as usize)
}

pub fn sysinfo(info: usize) -> SysResult {
    let (total, used) = mm::frames::usage();
    let page = jk_hal::addr::PAGE_SIZE as u64;
    let mut out = [0u8; 112];
    put_u64(&mut out, 0, now_ns() / 1_000_000_000);
    put_u64(&mut out, 32, total as u64 * page);
    put_u64(&mut out, 40, (total - used) as u64 * page);
    out[80..82]
        .copy_from_slice(&(sched::thread_count().min(u16::MAX as usize) as u16).to_le_bytes());
    put_u32(&mut out, 104, 1);
    uaccess::write(info, &out)?;
    Ok(0)
}

pub fn capget(header: usize, data: usize) -> SysResult {
    const VERSION_3: u32 = 0x2008_0522;
    let version = uaccess::read_u32(header)?;
    if version != VERSION_3 {
        // Tell the caller which version to use, as Linux does.
        uaccess::write_u32(header, VERSION_3)?;
        return if data == 0 { Ok(0) } else { Err(Errno::EINVAL) };
    }
    if data != 0 {
        // Two sets of {effective, permitted, inheritable}.
        let mut out = [0u8; 24];
        for set in 0..2 {
            put_u32(&mut out, set * 12, u32::MAX);
            put_u32(&mut out, set * 12 + 4, u32::MAX);
        }
        uaccess::write(data, &out)?;
    }
    Ok(0)
}

pub fn uname(buf: usize) -> SysResult {
    // Six fields of 65 bytes: sysname, nodename, release, version, machine,
    // domainname. Programs compare `release` with the Linux version they
    // need, so it names the Linux ABI level this kernel aims at.
    let mut out = [0u8; 65 * 6];
    let fields = [
        "Linux",
        crate::control::hostname().unwrap_or("jerboa"),
        "6.6.0-jerboa",
        concat!("Jerboa kernel ", env!("CARGO_PKG_VERSION")),
        arch::NAME,
        "(none)",
    ];
    for (i, field) in fields.iter().enumerate() {
        // A name longer than a field holds is cut: the last byte stays
        // the terminator.
        let len = field.len().min(64);
        out[i * 65..i * 65 + len].copy_from_slice(&field.as_bytes()[..len]);
    }
    uaccess::write(buf, &out)?;
    Ok(0)
}

pub fn getrandom(buf: usize, len: usize, flags: usize) -> SysResult {
    const GRND_NONBLOCK: usize = 1;
    const GRND_RANDOM: usize = 2;
    const GRND_INSECURE: usize = 4;
    if flags & !(GRND_NONBLOCK | GRND_RANDOM | GRND_INSECURE) != 0
        || flags & (GRND_RANDOM | GRND_INSECURE) == GRND_RANDOM | GRND_INSECURE
    {
        return Err(Errno::EINVAL);
    }
    // Linux blocks here until its generator is seeded. This kernel seeds
    // at boot or not at all until the entropy device is read, and says so
    // on the console: a call that waited could wait for ever.
    // As on Linux, one call returns at most 32 MiB - 1.
    let len = len.min(0x1ff_ffff);
    let mut chunk = [0u8; 256];
    let mut done = 0;
    while done < len {
        let n = (len - done).min(chunk.len());
        crate::random::fill(&mut chunk[..n]);
        match uaccess::write(buf + done, &chunk[..n]) {
            Ok(()) => done += n,
            Err(e) if done == 0 => return Err(e),
            Err(_) => break,
        }
    }
    Ok(done)
}
