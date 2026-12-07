//! POSIX timers (`timer_create`): a process's own timers, each with a
//! clock and a way to say it expired.
//!
//! A timer on the monotonic or the wall clock is a [`Periodic`]. A timer
//! on a CPU-time clock has no interrupt of its own: it looks at the clock
//! when that much wall time has passed that the CPU time could have
//! reached its expiration (a thread runs on one CPU at a time; a process
//! on every CPU at once), and looks again later when it has not. It never
//! fires early and fires late by at most a look.
//!
//! While a timer's signal waits to be taken, the expirations that follow
//! are counted as overruns instead of being sent again, as on Linux.

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicU64, Ordering};

use jk_core::abi::errno::Errno;
use jk_hal::sync::SpinLock;
use jk_hal::time::now_ns;

use crate::process::Process;
use crate::sched::Tid;
use crate::signal::{self, SI_TIMER, SigInfo};
use crate::syscall::time::Clock;
use crate::time::Periodic;

/// At most this many timers per process, as a bound on what a program
/// can make the kernel hold.
pub const MAX: usize = 4096;
/// The largest overrun told, `DELAYTIMER_MAX`.
const OVERRUN_MAX: u64 = i32::MAX as u64;

/// How a timer says it expired.
#[derive(Clone, Copy)]
pub enum Notify {
    /// `SIGEV_NONE`: it does not; the program asks with `timer_gettime`.
    None,
    /// `SIGEV_SIGNAL`: a signal to the process.
    Process(u8),
    /// `SIGEV_THREAD_ID`: a signal to one thread.
    Thread(u8, Tid),
}

struct CpuState {
    /// The CPU time of the next expiration, on the timer's clock; 0 when
    /// disarmed.
    deadline: u64,
    interval: u64,
}

pub struct PosixTimer {
    id: i32,
    clock: Clock,
    notify: Notify,
    value: u64,
    process: Weak<Process>,
    /// Expirations not told since the last signal was sent.
    overrun: AtomicU64,
    /// For a CPU-time clock, the thread whose time it counts (the process's
    /// when `None`).
    thread: Option<Tid>,
    cpu: SpinLock<CpuState>,
    /// Fires on wall time: the expiration itself for a wall clock, the
    /// next look for a CPU-time one.
    periodic: Arc<Periodic>,
}

impl PosixTimer {
    pub fn new(
        process: &Arc<Process>,
        id: i32,
        clock: Clock,
        notify: Notify,
        value: u64,
        caller: Tid,
    ) -> Arc<PosixTimer> {
        Arc::new_cyclic(|me: &Weak<PosixTimer>| {
            let me = me.clone();
            PosixTimer {
                id,
                clock,
                notify,
                value,
                process: Arc::downgrade(process),
                overrun: AtomicU64::new(0),
                thread: (clock == Clock::ThreadCpu).then_some(caller),
                cpu: SpinLock::new(CpuState {
                    deadline: 0,
                    interval: 0,
                }),
                periodic: Periodic::new(move |periods| {
                    if let Some(timer) = me.upgrade() {
                        timer.fired(periods);
                    }
                }),
            }
        })
    }

    fn cpu_clock(&self) -> bool {
        matches!(self.clock, Clock::ProcessCpu | Clock::ThreadCpu)
    }

    /// The time on the timer's clock now: CPU time for a CPU-time clock,
    /// `None` when what it counts is gone.
    fn cpu_now(&self) -> Option<u64> {
        let process = self.process.upgrade()?;
        match self.thread {
            Some(tid) => process.thread(tid).map(|t| t.cpu_time()),
            None => Some(process.cpu_time()),
        }
    }

    /// Wall time until the CPU time could reach `deadline`.
    fn look_after(&self, left: u64) -> u64 {
        let cpus = match self.thread {
            Some(_) => 1,
            None => self.process.upgrade().map_or(1, |p| {
                p.thread_count().clamp(1, jk_hal::cpu::online()) as u64
            }),
        };
        (left / cpus).max(1)
    }

    #[allow(
        clippy::manual_checked_ops,
        reason = "a one-shot timer is the zero interval, not a failed division"
    )]
    fn fired(&self, periods: u64) {
        if !self.cpu_clock() {
            self.expired(periods);
            return;
        }
        let Some(now) = self.cpu_now() else {
            return;
        };
        let periods = {
            let mut cpu = self.cpu.lock();
            if cpu.deadline == 0 {
                return;
            }
            if now < cpu.deadline {
                let left = cpu.deadline - now;
                drop(cpu);
                self.periodic
                    .set(Some(now_ns().saturating_add(self.look_after(left))), 0);
                return;
            }
            if cpu.interval == 0 {
                cpu.deadline = 0;
                1
            } else {
                let late = (now - cpu.deadline) / cpu.interval;
                cpu.deadline += (late + 1) * cpu.interval;
                let left = cpu.deadline - now;
                drop(cpu);
                self.periodic
                    .set(Some(now_ns().saturating_add(self.look_after(left))), 0);
                late + 1
            }
        };
        self.expired(periods);
    }

    /// Tells that the timer expired `periods` times.
    fn expired(&self, periods: u64) {
        let (signo, thread) = match self.notify {
            Notify::None => return,
            Notify::Process(signo) => (signo, None),
            Notify::Thread(signo, tid) => (signo, Some(tid)),
        };
        let Some(process) = self.process.upgrade() else {
            return;
        };
        let thread = match thread {
            Some(tid) => match process.thread(tid) {
                Some(t) => Some(t),
                None => return,
            },
            None => None,
        };
        let bit = signal::bit(signo);
        let waiting = process.signals.pending_set() & bit != 0
            || thread
                .as_ref()
                .is_some_and(|t| t.user.signals.lock().pending.set() & bit != 0);
        if waiting {
            self.add_overrun(periods);
            return;
        }
        self.overrun.store(0, Ordering::Relaxed);
        self.add_overrun(periods - 1);
        let overrun = self.overrun.load(Ordering::Relaxed);
        let info = SigInfo {
            signo,
            code: SI_TIMER,
            // si_tid and si_overrun, then si_value.
            fields: [(self.id as u32 as u64) | (overrun << 32), self.value, 0],
        };
        match thread {
            Some(t) => signal::send_thread(&t, info),
            None => signal::send_process(&process, info),
        }
    }

    fn add_overrun(&self, n: u64) {
        let _ = self
            .overrun
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |o| {
                Some(o.saturating_add(n).min(OVERRUN_MAX))
            });
    }

    /// Arms the timer at `value` (relative, or on the clock when
    /// `absolute`) and every `interval` after; a zero `value` disarms it.
    /// Returns what [`PosixTimer::get`] said before.
    pub fn set(&self, value: u64, interval: u64, absolute: bool) -> Result<(u64, u64), Errno> {
        let old = self.get();
        if !self.cpu_clock() {
            let deadline = match value {
                0 => None,
                v if absolute => Some(crate::syscall::time::to_deadline(self.clock, v)?),
                v => Some(now_ns().saturating_add(v)),
            };
            self.periodic.set(deadline, interval);
            return Ok(old);
        }
        let now = self.cpu_now().ok_or(Errno::EINVAL)?;
        let deadline = match value {
            0 => 0,
            v if absolute => v.max(1),
            v => now.saturating_add(v),
        };
        *self.cpu.lock() = CpuState { deadline, interval };
        let look = (deadline != 0)
            .then(|| now_ns().saturating_add(self.look_after(deadline.saturating_sub(now))));
        self.periodic.set(look, 0);
        Ok(old)
    }

    /// Time left until the next expiration, and the interval.
    pub fn get(&self) -> (u64, u64) {
        if !self.cpu_clock() {
            return self.periodic.get();
        }
        let cpu = self.cpu.lock();
        let (deadline, interval) = (cpu.deadline, cpu.interval);
        drop(cpu);
        if deadline == 0 {
            return (0, interval);
        }
        let now = self.cpu_now().unwrap_or(deadline);
        (deadline.saturating_sub(now).max(1), interval)
    }

    pub fn overrun(&self) -> u64 {
        self.overrun.load(Ordering::Relaxed)
    }
}

/// A process's timers, by id.
pub struct Timers {
    map: SpinLock<BTreeMap<i32, Arc<PosixTimer>>>,
}

impl Default for Timers {
    fn default() -> Timers {
        Timers {
            map: SpinLock::new(BTreeMap::new()),
        }
    }
}

impl Timers {
    /// Makes a timer with the lowest free id.
    pub fn create(&self, make: impl FnOnce(i32) -> Arc<PosixTimer>) -> Result<i32, Errno> {
        let mut map = self.map.lock();
        if map.len() >= MAX {
            return Err(Errno::EAGAIN);
        }
        let id = (0..).find(|id| !map.contains_key(id)).unwrap_or(0);
        map.insert(id, make(id));
        Ok(id)
    }

    pub fn get(&self, id: usize) -> Result<Arc<PosixTimer>, Errno> {
        i32::try_from(id)
            .ok()
            .and_then(|id| self.map.lock().get(&id).cloned())
            .ok_or(Errno::EINVAL)
    }

    pub fn delete(&self, id: usize) -> Result<(), Errno> {
        let timer = i32::try_from(id)
            .ok()
            .and_then(|id| self.map.lock().remove(&id))
            .ok_or(Errno::EINVAL)?;
        // Dropped, and so disarmed, outside the lock.
        drop(timer);
        Ok(())
    }

    /// Every timer goes, when the process ends.
    pub fn clear(&self) {
        let all = core::mem::take(&mut *self.map.lock());
        drop(all);
    }
}
