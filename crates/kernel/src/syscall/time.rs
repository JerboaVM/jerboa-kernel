//! Clocks, sleeping and interval timers.

use alloc::sync::Arc;

use jk_core::abi::errno::Errno;
use jk_hal::time::now_ns;

use super::{Caller, SysResult};
use crate::sched::{
    self, Tid,
    wait::{self, Wake},
};
use crate::signal::{self, SI_KERNEL, SIGALRM, SigInfo};
use crate::time::{self, Periodic};
use crate::timers::{Notify, PosixTimer};
use crate::uaccess::{self, get_u64, put_u64};

pub const CLOCK_REALTIME: usize = 0;
pub const CLOCK_MONOTONIC: usize = 1;
const CLOCK_PROCESS_CPUTIME_ID: usize = 2;
const CLOCK_THREAD_CPUTIME_ID: usize = 3;
const CLOCK_MONOTONIC_RAW: usize = 4;
const CLOCK_REALTIME_COARSE: usize = 5;
const CLOCK_MONOTONIC_COARSE: usize = 6;
const CLOCK_BOOTTIME: usize = 7;
const CLOCK_REALTIME_ALARM: usize = 8;
const CLOCK_BOOTTIME_ALARM: usize = 9;
const CLOCK_TAI: usize = 11;

/// What a clock id counts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Clock {
    /// Since boot. The VM is never suspended behind the kernel's back, so
    /// the monotonic and the boot-time clocks are the same.
    Monotonic,
    /// Since the Unix epoch.
    Realtime,
    ProcessCpu,
    ThreadCpu,
}

pub fn clock(id: usize) -> Result<Clock, Errno> {
    match id {
        CLOCK_MONOTONIC
        | CLOCK_MONOTONIC_RAW
        | CLOCK_MONOTONIC_COARSE
        | CLOCK_BOOTTIME
        | CLOCK_BOOTTIME_ALARM => Ok(Clock::Monotonic),
        // No leap seconds are announced to the kernel: TAI reads as UTC.
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE | CLOCK_REALTIME_ALARM | CLOCK_TAI => {
            Ok(Clock::Realtime)
        }
        CLOCK_PROCESS_CPUTIME_ID => Ok(Clock::ProcessCpu),
        CLOCK_THREAD_CPUTIME_ID => Ok(Clock::ThreadCpu),
        _ => Err(Errno::EINVAL),
    }
}

/// Turns a time on `clock` into the kernel's time since boot.
pub fn to_deadline(clock: Clock, at: u64) -> Result<u64, Errno> {
    match clock {
        Clock::Monotonic => Ok(at),
        Clock::Realtime => Ok(at.saturating_sub(time::realtime_offset())),
        Clock::ProcessCpu | Clock::ThreadCpu => Err(Errno::EINVAL),
    }
}

/// Dynamic CPU-time clock IDs (`clockid_t < 0`, Linux `posix-timers.h`),
/// as returned by `pthread_getcpuclockid` and `clock_getcpuclockid`.
///
/// Bit layout of a negative signed 32-bit `clockid_t`:
/// - bits 0..=1: clock subtype (`0` PROF, `1` VIRT, `2` SCHED; `3` is FD)
/// - bit 2: `1` for per-thread, `0` for per-process
/// - bits 3..=31: bitwise NOT of the target TID or PID (`0` means caller)
#[derive(Clone, Copy, PartialEq, Eq)]
enum DynamicCpuClock {
    Thread(Tid),
    Process(Tid),
}

fn dynamic_cpu_clock(id: usize) -> Option<DynamicCpuClock> {
    // clockid_t is a signed 32-bit int; accept both sign-extended and
    // zero-extended negative 32-bit values in the 64-bit syscall register.
    let hi = id >> 32;
    if hi != 0 && hi != 0xffff_ffff {
        return None;
    }
    let raw = id as i32;
    if raw >= 0 {
        return None;
    }
    const CPUCLOCK_CLOCK_MASK: i32 = 3;
    const CPUCLOCK_PERTHREAD_MASK: i32 = 4;
    const CPUCLOCK_MAX: i32 = 3;
    if (raw & CPUCLOCK_CLOCK_MASK) >= CPUCLOCK_MAX {
        return None;
    }
    let target = !(raw >> 3) as Tid;
    if raw & CPUCLOCK_PERTHREAD_MASK != 0 {
        Some(DynamicCpuClock::Thread(target))
    } else {
        Some(DynamicCpuClock::Process(target))
    }
}

fn dynamic_cpu_time(c: &Caller, dyn_clock: DynamicCpuClock) -> Result<u64, Errno> {
    match dyn_clock {
        DynamicCpuClock::Thread(0) => Ok(c.thread.cpu_time()),
        DynamicCpuClock::Thread(tid) => sched::find(tid).map(|t| t.cpu_time()).ok_or(Errno::EINVAL),
        DynamicCpuClock::Process(0) => Ok(c.process.cpu_time()),
        DynamicCpuClock::Process(pid) => crate::process::find(pid)
            .map(|p| p.cpu_time())
            .ok_or(Errno::EINVAL),
    }
}

pub fn clock_gettime(c: &Caller, id: usize, ts: usize) -> SysResult {
    let ns = if let Some(dyn_clock) = dynamic_cpu_clock(id) {
        dynamic_cpu_time(c, dyn_clock)?
    } else {
        match clock(id)? {
            Clock::Monotonic => now_ns(),
            Clock::Realtime => time::realtime_ns(),
            Clock::ProcessCpu => c.process.cpu_time(),
            Clock::ThreadCpu => c.thread.cpu_time(),
        }
    };
    uaccess::write_timespec(ts, ns)?;
    Ok(0)
}

pub fn clock_getres(c: &Caller, id: usize, ts: usize) -> SysResult {
    if let Some(dyn_clock) = dynamic_cpu_clock(id) {
        let _ = dynamic_cpu_time(c, dyn_clock)?;
    } else {
        clock(id)?;
    }
    if ts != 0 {
        uaccess::write_timespec(ts, 1)?;
    }
    Ok(0)
}

pub fn clock_nanosleep(id: usize, flags: usize, request: usize, remain: usize) -> SysResult {
    const TIMER_ABSTIME: usize = 1;
    let clock = clock(id)?;
    let time = uaccess::read_timespec(request)?;
    let absolute = flags & TIMER_ABSTIME != 0;
    let deadline = if absolute {
        to_deadline(clock, time)?
    } else {
        to_deadline(clock, 0).map(|_| now_ns().saturating_add(time))?
    };
    loop {
        match wait::sleep_until(deadline, true) {
            Wake::TimedOut => return Ok(0),
            // Woken by something that is not this sleep's business.
            Wake::Ready => {}
            Wake::Interrupted if absolute => return Err(Errno::ERESTARTNOHAND),
            Wake::Interrupted => {
                if remain != 0 {
                    uaccess::write_timespec(remain, deadline.saturating_sub(now_ns()))?;
                }
                return Err(Errno::EINTR);
            }
        }
    }
}

pub fn gettimeofday(tv: usize) -> SysResult {
    if tv != 0 {
        let ns = time::realtime_ns();
        let mut out = [0u8; 16];
        put_u64(&mut out, 0, ns / 1_000_000_000);
        put_u64(&mut out, 8, ns % 1_000_000_000 / 1000);
        uaccess::write(tv, &out)?;
    }
    Ok(0)
}

pub fn time(out: usize) -> SysResult {
    let seconds = time::realtime_ns() / 1_000_000_000;
    if out != 0 {
        uaccess::write_u64(out, seconds)?;
    }
    Ok(seconds as usize)
}

const ITIMER_REAL: usize = 0;

/// The process's real-time interval timer, created on first use.
fn itimer(c: &Caller) -> Arc<Periodic> {
    let mut slot = c.process.itimer.lock();
    slot.get_or_insert_with(|| {
        // Weak: the timer must not keep a dead process alive.
        let process = Arc::downgrade(c.process);
        Periodic::new(move |_| {
            if let Some(process) = process.upgrade() {
                signal::send_process(
                    &process,
                    SigInfo {
                        signo: SIGALRM,
                        code: SI_KERNEL,
                        fields: [0; 3],
                    },
                );
            }
        })
    })
    .clone()
}

/// Reads a `struct timeval` as nanoseconds.
fn timeval(raw: &[u8], at: usize) -> Result<u64, Errno> {
    let (sec, usec) = (get_u64(raw, at) as i64, get_u64(raw, at + 8) as i64);
    if sec < 0 || !(0..1_000_000).contains(&usec) {
        return Err(Errno::EINVAL);
    }
    Ok((sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(usec as u64 * 1000))
}

/// Writes `(value, interval)` nanoseconds as a `struct itimerval`.
fn write_itimerval(addr: usize, (value, interval): (u64, u64)) -> Result<(), Errno> {
    let mut out = [0u8; 32];
    // Microseconds round up: a timer that still has time left must not
    // read as disarmed.
    for (at, ns) in [(0, interval), (16, value)] {
        put_u64(&mut out, at, ns / 1_000_000_000);
        put_u64(
            &mut out,
            at + 8,
            (ns % 1_000_000_000).div_ceil(1000).min(999_999),
        );
    }
    uaccess::write(addr, &out)
}

pub fn setitimer(c: &Caller, which: usize, new: usize, old: usize) -> SysResult {
    if which != ITIMER_REAL {
        return Err(Errno::EINVAL);
    }
    let (value, interval) = if new == 0 {
        (0, 0)
    } else {
        let raw = uaccess::read::<32>(new)?;
        (timeval(&raw, 16)?, timeval(&raw, 0)?)
    };
    let before = itimer(c).set(
        (value != 0).then(|| now_ns().saturating_add(value)),
        interval,
    );
    if old != 0 {
        write_itimerval(old, before)?;
    }
    Ok(0)
}

pub fn getitimer(c: &Caller, which: usize, value: usize) -> SysResult {
    if which != ITIMER_REAL {
        return Err(Errno::EINVAL);
    }
    write_itimerval(value, itimer(c).get())?;
    Ok(0)
}

pub fn alarm(c: &Caller, seconds: usize) -> SysResult {
    let value = (seconds as u64).saturating_mul(1_000_000_000);
    let (left, _) = itimer(c).set((value != 0).then(|| now_ns().saturating_add(value)), 0);
    // Seconds left of the previous alarm, rounded up.
    Ok(left.div_ceil(1_000_000_000) as usize)
}

/// Reads a `struct itimerspec` as `(value, interval)` nanoseconds.
fn read_itimerspec(addr: usize) -> Result<(u64, u64), Errno> {
    let raw = uaccess::read::<32>(addr)?;
    let one = |at: usize| {
        let (sec, nsec) = (get_u64(&raw, at) as i64, get_u64(&raw, at + 8) as i64);
        if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
            return Err(Errno::EINVAL);
        }
        Ok((sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(nsec as u64))
    };
    Ok((one(16)?, one(0)?))
}

fn write_itimerspec(addr: usize, (value, interval): (u64, u64)) -> Result<(), Errno> {
    uaccess::write_timespec(addr, interval)?;
    uaccess::write_timespec(addr + 16, value)
}

/// `timer_create`: a timer on `clock` that tells its expirations as
/// `struct sigevent` at `event` says, a signal of `SIGALRM` when null.
pub fn timer_create(c: &Caller, clock_id: usize, event: usize, out: usize) -> SysResult {
    const SIGEV_SIGNAL: u32 = 0;
    const SIGEV_NONE: u32 = 1;
    const SIGEV_THREAD_ID: u32 = 4;
    let (clock, timer_thread) = if let Some(dyn_clock) = dynamic_cpu_clock(clock_id) {
        match dyn_clock {
            DynamicCpuClock::Thread(0) => (Clock::ThreadCpu, Some(c.thread.tid)),
            DynamicCpuClock::Thread(tid) => {
                c.process.thread(tid).ok_or(Errno::EINVAL)?;
                (Clock::ThreadCpu, Some(tid))
            }
            DynamicCpuClock::Process(0) => (Clock::ProcessCpu, None),
            DynamicCpuClock::Process(pid) if pid == c.process.pid => (Clock::ProcessCpu, None),
            DynamicCpuClock::Process(_) => return Err(Errno::EINVAL),
        }
    } else {
        let cl = clock(clock_id)?;
        let th = (cl == Clock::ThreadCpu).then_some(c.thread.tid);
        (cl, th)
    };
    let (notify, value) = if event == 0 {
        (Notify::Process(SIGALRM), None)
    } else {
        let raw = uaccess::read::<20>(event)?;
        let signo = uaccess::get_u32(&raw, 8);
        let how = uaccess::get_u32(&raw, 12);
        let tid = uaccess::get_u32(&raw, 16);
        let signal = || {
            u8::try_from(signo)
                .ok()
                .filter(|s| (1..=signal::NSIG as u8).contains(s))
                .ok_or(Errno::EINVAL)
        };
        let notify = match how {
            SIGEV_NONE => Notify::None,
            SIGEV_SIGNAL => Notify::Process(signal()?),
            // A thread of this process only.
            SIGEV_THREAD_ID => {
                c.process.thread(tid).ok_or(Errno::EINVAL)?;
                Notify::Thread(signal()?, tid)
            }
            // SIGEV_THREAD is the C library's, made of SIGEV_THREAD_ID.
            _ => return Err(Errno::EINVAL),
        };
        (notify, Some(get_u64(&raw, 0)))
    };
    let id = c.process.timers.create(|id| {
        // With no event the value is the timer's own id.
        let value = value.unwrap_or(id as u64);
        PosixTimer::new(c.process, id, clock, notify, value, timer_thread)
    })?;
    if let Err(e) = uaccess::write_u32(out, id as u32) {
        let _ = c.process.timers.delete(id as usize);
        return Err(e);
    }
    Ok(0)
}

pub fn timer_settime(c: &Caller, id: usize, flags: usize, new: usize, old: usize) -> SysResult {
    const TIMER_ABSTIME: usize = 1;
    if flags & !TIMER_ABSTIME != 0 {
        return Err(Errno::EINVAL);
    }
    let timer = c.process.timers.get(id)?;
    let (value, interval) = read_itimerspec(new)?;
    let before = timer.set(value, interval, flags & TIMER_ABSTIME != 0)?;
    if old != 0 {
        write_itimerspec(old, before)?;
    }
    Ok(0)
}

pub fn timer_gettime(c: &Caller, id: usize, out: usize) -> SysResult {
    let timer = c.process.timers.get(id)?;
    write_itimerspec(out, timer.get())?;
    Ok(0)
}

pub fn timer_getoverrun(c: &Caller, id: usize) -> SysResult {
    Ok(c.process.timers.get(id)?.overrun() as usize)
}

pub fn timer_delete(c: &Caller, id: usize) -> SysResult {
    c.process.timers.delete(id).map(|()| 0)
}
