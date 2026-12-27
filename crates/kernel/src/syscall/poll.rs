//! Waiting for descriptors: `poll`, `select`, `epoll` and `timerfd`.

use alloc::sync::Arc;
use alloc::vec::Vec;

use jk_core::abi::errno::Errno;
use jk_hal::time::now_ns;

use super::time::{Clock, clock, to_deadline};
use super::{Caller, SysResult, read_sigset};
use crate::fs::epoll::Epoll;
use crate::fs::timerfd::TimerFd;
use crate::fs::{
    self, Events, O_CLOEXEC, O_NONBLOCK, O_RDWR, Observer, OpenFile, POLLERR, POLLHUP, POLLIN,
    POLLNVAL, POLLOUT, POLLPRI,
};
use crate::sched::{self, Thread};
use crate::signal;
use crate::uaccess::{self, get_u32, get_u64, put_u32, put_u64};

/// How long a call may wait.
pub enum Timeout {
    /// Milliseconds; negative waits forever.
    Millis(i32),
    /// The address of a `struct timespec`; null waits forever.
    Timespec(usize),
}

impl Timeout {
    fn deadline(&self) -> Result<Option<u64>, Errno> {
        match *self {
            Timeout::Millis(ms) if ms < 0 => Ok(None),
            Timeout::Millis(ms) => Ok(Some(now_ns() + ms as u64 * 1_000_000)),
            Timeout::Timespec(0) => Ok(None),
            Timeout::Timespec(addr) => {
                Ok(Some(now_ns().saturating_add(uaccess::read_timespec(addr)?)))
            }
        }
    }
}

/// Wakes a thread that waits on several files at once.
struct Waker(Arc<Thread>);

impl Observer for Waker {
    fn notify(&self) {
        sched::wake(&self.0);
    }
}

/// One entry of what a call watches.
#[derive(Clone)]
enum Watch {
    /// An entry the program asked to be ignored.
    Skip,
    /// A descriptor that is not open: reported as `POLLNVAL`.
    Missing,
    File(Arc<OpenFile>, Events),
}

/// Waits until one of `items` has one of the events asked of it, and
/// returns what each has. All zeroes means the time ran out.
fn wait_ready(items: &[Watch], deadline: Option<u64>) -> Result<Vec<Events>, Errno> {
    let me = sched::current();
    let observer: Arc<dyn Observer> = Arc::new(Waker(me.clone()));
    let hubs = || {
        items.iter().filter_map(|w| {
            if let Watch::File(f, _) = w {
                f.file.hub()
            } else {
                None
            }
        })
    };
    for hub in hubs() {
        hub.add(Arc::downgrade(&observer));
    }
    let scan = || -> (Vec<Events>, bool) {
        let mut any = false;
        let found = items
            .iter()
            .map(|watch| {
                let events = match watch {
                    Watch::Skip => 0,
                    Watch::Missing => POLLNVAL,
                    Watch::File(file, wanted) => file.file.poll() & (wanted | POLLERR | POLLHUP),
                };
                any |= events != 0;
                events
            })
            .collect();
        (found, any)
    };
    let result = loop {
        // Asleep first, look second: a file that becomes ready after the
        // scan wakes a thread that is already marked as sleeping.
        sched::prepare_to_block();
        let (found, any) = scan();
        if any || deadline.is_some_and(|d| now_ns() >= d) {
            sched::cancel_block();
            break Ok(found);
        }
        if me.interrupted() {
            sched::cancel_block();
            break Err(Errno::EINTR);
        }
        let timer = deadline.map(|d| crate::time::add_wake(d, me.clone()));
        sched::schedule();
        if let Some(timer) = timer {
            crate::time::cancel(timer);
        }
    };
    for hub in hubs() {
        hub.remove(&observer);
    }
    result
}

/// Most descriptors one `poll` may name.
const MAX_POLL: usize = 65536;

fn do_poll(fds: usize, count: usize, deadline: Option<u64>) -> SysResult {
    if count > MAX_POLL {
        return Err(Errno::EINVAL);
    }
    let process = sched::current_process().ok_or(Errno::ESRCH)?;
    // `struct pollfd`: fd (int), events (short), revents (short).
    let mut items = Vec::with_capacity(count);
    for i in 0..count {
        let raw = uaccess::read::<8>(fds + i * 8)?;
        let fd = get_u32(&raw, 0) as i32;
        let wanted = Events::from(u16::from_le_bytes([raw[4], raw[5]]));
        items.push(if fd < 0 {
            Watch::Skip
        } else {
            match process.files.get(fd as usize) {
                Ok(file) => Watch::File(file, wanted),
                Err(_) => Watch::Missing,
            }
        });
    }
    let found = wait_ready(&items, deadline)?;
    let mut ready = 0;
    for (i, events) in found.into_iter().enumerate() {
        if events != 0 {
            ready += 1;
        }
        uaccess::write(fds + i * 8 + 6, &(events as u16).to_le_bytes())?;
    }
    Ok(ready)
}

pub fn poll(fds: usize, count: usize, timeout_ms: i32) -> SysResult {
    do_poll(fds, count, Timeout::Millis(timeout_ms).deadline()?)
}

pub fn ppoll(fds: usize, count: usize, timeout: usize, mask: usize, size: usize) -> SysResult {
    let deadline = Timeout::Timespec(timeout).deadline()?;
    if let Some(mask) = read_sigset(mask, size)? {
        signal::set_temporary_mask(mask);
    }
    do_poll(fds, count, deadline)
}

/// Descriptors `select` can name (`FD_SETSIZE`).
const FD_SETSIZE: usize = 1024;

fn do_select(n: usize, sets: [usize; 3], deadline: Option<u64>) -> SysResult {
    if n > FD_SETSIZE {
        return Err(Errno::EINVAL);
    }
    let process = sched::current_process().ok_or(Errno::ESRCH)?;
    let bytes = n.div_ceil(64) * 8;
    // What each of the three sets asks of a descriptor, as `poll` events.
    const WANTS: [Events; 3] = [POLLIN | POLLHUP | POLLERR, POLLOUT | POLLERR, POLLPRI];
    let mut input = [[0u8; FD_SETSIZE / 8]; 3];
    for (set, addr) in input.iter_mut().zip(sets) {
        if addr != 0 {
            jk_hal::user::copy_in(&mut set[..bytes], addr).map_err(|_| Errno::EFAULT)?;
        }
    }
    let mut items = Vec::new();
    let mut fds = Vec::new();
    for fd in 0..n {
        let mut wanted = 0;
        for (set, wants) in input.iter().zip(WANTS) {
            if set[fd / 8] & (1 << (fd % 8)) != 0 {
                wanted |= wants;
            }
        }
        if wanted != 0 {
            // Unlike poll, a descriptor that is not open is an error.
            items.push(Watch::File(process.files.get(fd)?, wanted));
            fds.push(fd);
        }
    }
    let found = wait_ready(&items, deadline)?;
    let mut output = [[0u8; FD_SETSIZE / 8]; 3];
    let mut ready = 0;
    for (&fd, events) in fds.iter().zip(found) {
        for (i, wants) in WANTS.iter().enumerate() {
            // Only what the set asked for, and only if it asked.
            if input[i][fd / 8] & (1 << (fd % 8)) != 0 && events & wants != 0 {
                output[i][fd / 8] |= 1 << (fd % 8);
                ready += 1;
            }
        }
    }
    for (set, addr) in output.iter().zip(sets) {
        if addr != 0 {
            uaccess::write(addr, &set[..bytes])?;
        }
    }
    Ok(ready)
}

pub fn select(n: usize, read: usize, write: usize, except: usize, timeout: usize) -> SysResult {
    let deadline = if timeout == 0 {
        None
    } else {
        // `struct timeval`.
        let raw = uaccess::read::<16>(timeout)?;
        let (sec, usec) = (get_u64(&raw, 0) as i64, get_u64(&raw, 8) as i64);
        if sec < 0 || usec < 0 {
            return Err(Errno::EINVAL);
        }
        Some(
            now_ns()
                .saturating_add((sec as u64).saturating_mul(1_000_000_000))
                .saturating_add(usec as u64 * 1000),
        )
    };
    do_select(n, [read, write, except], deadline)
}

pub fn pselect(
    n: usize,
    read: usize,
    write: usize,
    except: usize,
    timeout: usize,
    sigmask: usize,
) -> SysResult {
    let deadline = Timeout::Timespec(timeout).deadline()?;
    if sigmask != 0 {
        // The sixth argument points at {mask pointer, mask size}.
        let raw = uaccess::read::<16>(sigmask)?;
        if let Some(mask) = read_sigset(get_u64(&raw, 0) as usize, get_u64(&raw, 8) as usize)? {
            signal::set_temporary_mask(mask);
        }
    }
    do_select(n, [read, write, except], deadline)
}

pub fn epoll_create(c: &Caller, flags: Result<usize, Errno>) -> SysResult {
    let flags = flags? as u32;
    if flags & !O_CLOEXEC != 0 {
        return Err(Errno::EINVAL);
    }
    c.process.files.install(
        OpenFile::new(Epoll::new(), O_RDWR),
        flags & O_CLOEXEC != 0,
        0,
    )
}

/// `struct epoll_event` is packed on x86_64 and padded on ARM64.
#[cfg(target_arch = "x86_64")]
const EPOLL_EVENT: usize = 12;
#[cfg(any(target_arch = "aarch64", target_family = "wasm"))]
const EPOLL_EVENT: usize = 16;
const EPOLL_DATA: usize = EPOLL_EVENT - 8;

/// Runs `f` on the epoll instance behind `epfd`.
fn with_epoll<R>(
    c: &Caller,
    epfd: usize,
    f: impl FnOnce(&Epoll) -> Result<R, Errno>,
) -> Result<R, Errno> {
    let file = c.process.files.get(epfd)?;
    f(file
        .file
        .as_any()
        .downcast_ref::<Epoll>()
        .ok_or(Errno::EINVAL)?)
}

pub fn epoll_ctl(c: &Caller, epfd: usize, op: usize, fd: usize, event: usize) -> SysResult {
    // In the order Linux looks: both descriptors, then whether the file
    // can be waited for at all, and only then what `epfd` is.
    c.process.files.get(epfd)?;
    let target = c.process.files.get(fd)?;
    if target.file.hub().is_none() {
        return Err(Errno::EPERM);
    }
    let (events, data) = if op == fs::epoll::EPOLL_CTL_DEL {
        (0, 0)
    } else {
        let raw = uaccess::read::<EPOLL_EVENT>(event)?;
        (get_u32(&raw, 0), get_u64(&raw, EPOLL_DATA))
    };
    with_epoll(c, epfd, |epoll| epoll.ctl(op, fd, &target, events, data)).map(|()| 0)
}

/// Most events one call returns: bounds the kernel memory a call can use.
const MAX_EVENTS: usize = 4096;

pub fn epoll_wait(
    c: &Caller,
    epfd: usize,
    events: usize,
    max: usize,
    timeout: Timeout,
    mask: usize,
    size: usize,
) -> SysResult {
    if max as i32 <= 0 {
        return Err(Errno::EINVAL);
    }
    let deadline = timeout.deadline()?;
    if let Some(mask) = read_sigset(mask, size)? {
        signal::set_temporary_mask(mask);
    }
    let found = with_epoll(c, epfd, |epoll| epoll.wait(max.min(MAX_EVENTS), deadline))?;
    for (i, (ready, data)) in found.iter().enumerate() {
        let mut out = [0u8; EPOLL_EVENT];
        put_u32(&mut out, 0, *ready);
        put_u64(&mut out, EPOLL_DATA, *data);
        uaccess::write(events + i * EPOLL_EVENT, &out)?;
    }
    Ok(found.len())
}

const TFD_TIMER_ABSTIME: usize = 1;

pub fn timerfd_create(c: &Caller, id: usize, flags: usize) -> SysResult {
    let flags = flags as u32;
    if flags & !(O_CLOEXEC | O_NONBLOCK) != 0 {
        return Err(Errno::EINVAL);
    }
    let realtime = match clock(id)? {
        Clock::Realtime => true,
        Clock::Monotonic => false,
        _ => return Err(Errno::EINVAL),
    };
    let file = Arc::new(TimerFd::new(realtime));
    c.process.files.install(
        OpenFile::new(file, flags & O_NONBLOCK),
        flags & O_CLOEXEC != 0,
        0,
    )
}

/// Runs `f` on the timer behind `fd`.
fn with_timer<R>(
    c: &Caller,
    fd: usize,
    f: impl FnOnce(&TimerFd) -> Result<R, Errno>,
) -> Result<R, Errno> {
    let file = c.process.files.get(fd)?;
    f(file
        .file
        .as_any()
        .downcast_ref::<TimerFd>()
        .ok_or(Errno::EINVAL)?)
}

/// Writes `(value, interval)` nanoseconds as a `struct itimerspec`.
fn write_itimerspec(addr: usize, (value, interval): (u64, u64)) -> Result<(), Errno> {
    let mut out = [0u8; 32];
    for (at, ns) in [(0, interval), (16, value)] {
        put_u64(&mut out, at, ns / 1_000_000_000);
        put_u64(&mut out, at + 8, ns % 1_000_000_000);
    }
    uaccess::write(addr, &out)
}

pub fn timerfd_settime(c: &Caller, fd: usize, flags: usize, new: usize, old: usize) -> SysResult {
    // Bit 1 is TFD_TIMER_CANCEL_ON_SET, which needs nothing here.
    if flags & !3 != 0 {
        return Err(Errno::EINVAL);
    }
    let interval = uaccess::read_timespec(new)?;
    let value = uaccess::read_timespec(new + 16)?;
    let before = with_timer(c, fd, |timer| {
        let deadline = if value == 0 {
            None
        } else if flags & TFD_TIMER_ABSTIME != 0 {
            Some(to_deadline(
                if timer.realtime {
                    Clock::Realtime
                } else {
                    Clock::Monotonic
                },
                value,
            )?)
        } else {
            Some(now_ns().saturating_add(value))
        };
        Ok(timer.set(deadline, interval))
    })?;
    if old != 0 {
        write_itimerspec(old, before)?;
    }
    Ok(0)
}

pub fn timerfd_gettime(c: &Caller, fd: usize, value: usize) -> SysResult {
    let now = with_timer(c, fd, |timer| Ok(timer.get()))?;
    write_itimerspec(value, now)?;
    Ok(0)
}
