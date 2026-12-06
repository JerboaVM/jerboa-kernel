//! The signal system calls.

use jk_core::abi::errno::Errno;
use jk_hal::time::now_ns;

use super::{Caller, SysResult, read_sigset};
use crate::fs::pidfd::PidFd;
use crate::process;
use crate::signal::{
    self, AltStack, MINSIGSTKSZ, NSIG, SI_TKILL, SI_USER, SIGKILL, SIGSTOP, SS_DISABLE, SS_ONSTACK,
    SigAction, SigInfo,
};
use crate::uaccess::{self, get_u32, get_u64, put_u32, put_u64};

/// A signal number from the application, checked.
fn signal_number(sig: usize) -> Result<u8, Errno> {
    if (1..=NSIG).contains(&sig) {
        Ok(sig as u8)
    } else {
        Err(Errno::EINVAL)
    }
}

pub fn sigaction(c: &Caller, sig: usize, act: usize, old: usize, size: usize) -> SysResult {
    if size != 8 {
        return Err(Errno::EINVAL);
    }
    let sig = signal_number(sig)?;
    // The kernel's `struct sigaction`: handler, flags, restorer, mask.
    let new = if act == 0 {
        None
    } else {
        if sig == SIGKILL || sig == SIGSTOP {
            return Err(Errno::EINVAL);
        }
        let raw = uaccess::read::<32>(act)?;
        Some(SigAction {
            handler: get_u64(&raw, 0) as usize,
            flags: get_u64(&raw, 8),
            restorer: get_u64(&raw, 16) as usize,
            mask: get_u64(&raw, 24),
        })
    };
    let before = match new {
        Some(action) => c.process.signals.set_action(sig, action),
        None => c.process.signals.action(sig),
    };
    if old != 0 {
        let mut out = [0u8; 32];
        put_u64(&mut out, 0, before.handler as u64);
        put_u64(&mut out, 8, before.flags);
        put_u64(&mut out, 16, before.restorer as u64);
        put_u64(&mut out, 24, before.mask);
        uaccess::write(old, &out)?;
    }
    Ok(0)
}

pub fn sigprocmask(how: usize, set: usize, old: usize, size: usize) -> SysResult {
    if size != 8 {
        return Err(Errno::EINVAL);
    }
    let new = if set == 0 {
        None
    } else {
        Some(uaccess::read_u64(set)?)
    };
    let before = signal::change_mask(how, new)?;
    if old != 0 {
        uaccess::write_u64(old, before)?;
    }
    Ok(0)
}

pub fn sigpending(set: usize, size: usize) -> SysResult {
    if size != 8 {
        return Err(Errno::EINVAL);
    }
    uaccess::write_u64(set, signal::pending())?;
    Ok(0)
}

/// `rt_sigsuspend` and, with a null mask, `pause`.
pub fn sigsuspend(mask: usize, size: usize) -> SysResult {
    let mask = read_sigset(mask, size)?;
    signal::suspend(mask);
    // Ends with EINTR once a handler has run; a signal that runs none
    // (or kills the process) never lets the call return.
    Err(Errno::ERESTARTNOHAND)
}

pub fn sigtimedwait(set: usize, info: usize, timeout: usize, size: usize) -> SysResult {
    if size != 8 {
        return Err(Errno::EINVAL);
    }
    let set = uaccess::read_u64(set)?;
    let deadline = if timeout == 0 {
        None
    } else {
        Some(now_ns().saturating_add(uaccess::read_timespec(timeout)?))
    };
    let taken = signal::wait_for(set, deadline)?;
    if info != 0 {
        uaccess::write(info, &taken.to_bytes())?;
    }
    Ok(taken.signo as usize)
}

pub fn sigaltstack(c: &Caller, new: usize, old: usize) -> SysResult {
    let sp = c.sp;
    let current = c.thread.user.signals.lock().altstack;
    if old != 0 {
        // `stack_t`: sp, flags (int), size.
        let mut out = [0u8; 24];
        put_u64(&mut out, 0, current.sp as u64);
        put_u32(&mut out, 8, current.flags(sp));
        put_u64(&mut out, 16, current.size as u64);
        uaccess::write(old, &out)?;
    }
    if new != 0 {
        let raw = uaccess::read::<24>(new)?;
        let flags = get_u32(&raw, 8);
        // A stack in use cannot be replaced under the handler running on it.
        if current.contains(sp) {
            return Err(Errno::EPERM);
        }
        let stack = if flags & SS_DISABLE != 0 {
            AltStack {
                sp: 0,
                size: 0,
                disabled: true,
            }
        } else {
            if flags & !SS_ONSTACK != 0 {
                return Err(Errno::EINVAL);
            }
            let size = get_u64(&raw, 16) as usize;
            if size < MINSIGSTKSZ {
                return Err(Errno::ENOMEM);
            }
            AltStack {
                sp: get_u64(&raw, 0) as usize,
                size,
                disabled: false,
            }
        };
        c.thread.user.signals.lock().altstack = stack;
    }
    Ok(0)
}

pub fn kill(c: &Caller, pid: i32, sig: usize) -> SysResult {
    use core::sync::atomic::Ordering;
    let group = |pgid: u32| -> alloc::vec::Vec<_> {
        process::all()
            .into_iter()
            .filter(|p| p.pgid.load(Ordering::Relaxed) == pgid)
            .collect()
    };
    let targets = match pid {
        0 => group(c.process.pgid.load(Ordering::Relaxed)),
        // Everybody but the caller and the first process, as on Linux,
        // where the first is `init`.
        -1 => process::all()
            .into_iter()
            .filter(|p| !p.is_first() && p.pid != c.process.pid)
            .collect(),
        pid if pid > 0 => process::find(pid as u32).into_iter().collect(),
        pid => group(pid.unsigned_abs()),
    };
    if targets.is_empty() {
        return Err(Errno::ESRCH);
    }
    if sig == 0 {
        return Ok(0);
    }
    let sig = signal_number(sig)?;
    for target in &targets {
        // One that has ended and waits to be asked about takes nothing.
        if !target.ended() {
            signal::send_process(target, SigInfo::user(sig, SI_USER, c.process.pid));
        }
    }
    Ok(0)
}

/// `tgkill` and, without a thread group, `tkill`.
pub fn tgkill(c: &Caller, tgid: Option<usize>, tid: usize, sig: usize) -> SysResult {
    let target = u32::try_from(tid)
        .ok()
        .and_then(crate::sched::find)
        .filter(|t| match (&t.process, tgid) {
            (None, _) => false,
            (Some(p), Some(tgid)) => p.pid as usize == tgid,
            (Some(_), None) => true,
        })
        .ok_or(Errno::ESRCH)?;
    if sig == 0 {
        return Ok(0);
    }
    let sig = signal_number(sig)?;
    signal::send_thread(&target, SigInfo::user(sig, SI_TKILL, c.process.pid));
    Ok(0)
}

/// `pidfd_open`: a descriptor of the process `pid`, closed on `exec`
/// always, as on Linux.
pub fn pidfd_open(c: &Caller, pid: usize, flags: usize) -> SysResult {
    const PIDFD_NONBLOCK: usize = 0o4000;
    const PIDFD_THREAD: usize = 0o200;
    if flags & !(PIDFD_NONBLOCK | PIDFD_THREAD) != 0 {
        return Err(Errno::EINVAL);
    }
    let pid = i32::try_from(pid)
        .ok()
        .filter(|p| *p > 0)
        .ok_or(Errno::EINVAL)?;
    let target = process::find(pid as u32).ok_or(Errno::ESRCH)?;
    let status = crate::fs::O_RDWR | (flags & PIDFD_NONBLOCK) as u32;
    c.process.files.install(
        crate::fs::OpenFile::new(alloc::sync::Arc::new(PidFd::new(&target)), status),
        true,
        0,
    )
}

/// The process a pidfd names; `EBADF` for another kind of descriptor.
pub fn pidfd_pid(c: &Caller, fd: usize) -> Result<PidTarget, Errno> {
    let file = c.process.files.get(fd)?;
    let pidfd = file
        .file
        .as_any()
        .downcast_ref::<PidFd>()
        .ok_or(Errno::EBADF)?;
    Ok(PidTarget {
        pid: pidfd.pid,
        alive: pidfd.process(),
    })
}

pub struct PidTarget {
    pub pid: u32,
    pub alive: Option<alloc::sync::Arc<process::Process>>,
}

/// `pidfd_send_signal`: `kill` through a pidfd. A `siginfo` of the
/// caller's own is not taken.
pub fn pidfd_send_signal(
    c: &Caller,
    fd: usize,
    sig: usize,
    info: usize,
    flags: usize,
) -> SysResult {
    if flags != 0 || info != 0 {
        return Err(Errno::EINVAL);
    }
    let target = pidfd_pid(c, fd)?;
    let process = target.alive.ok_or(Errno::ESRCH)?;
    if sig == 0 {
        return Ok(0);
    }
    let sig = signal_number(sig)?;
    if !process.ended() {
        signal::send_process(&process, SigInfo::user(sig, SI_USER, c.process.pid));
    }
    Ok(0)
}
