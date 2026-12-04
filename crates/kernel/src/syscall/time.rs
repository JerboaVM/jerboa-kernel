//! Clocks, sleeping and interval timers.

use alloc::sync::Arc;

use jk_core::abi::errno::Errno;
use jk_hal::time::now_ns;

use super::{Caller, SysResult};
use crate::sched::wait::{self, Wake};
use crate::signal::{self, SI_KERNEL, SIGALRM, SigInfo};
use crate::time::{self, Periodic};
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

pub fn clock_gettime(c: &Caller, id: usize, ts: usize) -> SysResult {
    let ns = match clock(id)? {
        Clock::Monotonic => now_ns(),
        Clock::Realtime => time::realtime_ns(),
        Clock::ProcessCpu => c.process.cpu_time(),
        Clock::ThreadCpu => c.thread.cpu_time(),
    };
    uaccess::write_timespec(ts, ns)?;
    Ok(0)
}

pub fn clock_getres(_c: &Caller, id: usize, ts: usize) -> SysResult {
    clock(id)?;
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
