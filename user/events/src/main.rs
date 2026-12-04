//! Descriptors that carry events: pipes, eventfd, timerfd, and the three
//! ways to wait on them, epoll, poll and select.
//!
//! Every check prints a line; the last line is `events: ok`. The C library
//! is declared by hand: the test programs have no dependencies.

use std::ffi::c_void;
use std::thread;
use std::time::{Duration, Instant};

const O_NONBLOCK: i32 = 0o4000;
const EFD_SEMAPHORE: i32 = 1;
const EPOLLIN: u32 = 1;
const EPOLLOUT: u32 = 4;
const EPOLLHUP: u32 = 0x10;
const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;
const EPOLL_CTL_ADD: i32 = 1;
const EPOLL_CTL_DEL: i32 = 2;
const EPOLL_CTL_MOD: i32 = 3;
const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;
const POLLHUP: i16 = 0x10;
const POLLNVAL: i16 = 0x20;
const CLOCK_MONOTONIC: i32 = 1;
const EAGAIN: i32 = 11;
const EBADF: i32 = 9;
const EEXIST: i32 = 17;
const ENOENT: i32 = 2;
const EPIPE: i32 = 32;

/// `struct epoll_event`: packed on x86_64 only, as Linux defines it.
#[cfg_attr(target_arch = "x86_64", repr(C, packed))]
#[cfg_attr(not(target_arch = "x86_64"), repr(C))]
#[derive(Clone, Copy, Default)]
struct EpollEvent {
    events: u32,
    data: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TimeSpec {
    sec: i64,
    nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ITimerSpec {
    interval: TimeSpec,
    value: TimeSpec,
}

#[repr(C)]
struct TimeVal {
    sec: i64,
    usec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FdSet([u64; 16]);

impl FdSet {
    fn of(fds: &[i32]) -> Self {
        let mut s = FdSet([0; 16]);
        for &fd in fds {
            s.0[fd as usize / 64] |= 1 << (fd % 64);
        }
        s
    }
    fn has(&self, fd: i32) -> bool {
        self.0[fd as usize / 64] & (1 << (fd % 64)) != 0
    }
}

unsafe extern "C" {
    fn pipe(fds: *mut i32) -> i32;
    fn pipe2(fds: *mut i32, flags: i32) -> i32;
    fn read(fd: i32, buf: *mut c_void, len: usize) -> isize;
    fn write(fd: i32, buf: *const c_void, len: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn dup(fd: i32) -> i32;
    fn eventfd(initial: u32, flags: i32) -> i32;
    fn epoll_create1(flags: i32) -> i32;
    fn epoll_ctl(ep: i32, op: i32, fd: i32, event: *mut EpollEvent) -> i32;
    fn epoll_wait(ep: i32, events: *mut EpollEvent, max: i32, timeout_ms: i32) -> i32;
    fn poll(fds: *mut PollFd, n: u64, timeout_ms: i32) -> i32;
    fn select(n: i32, r: *mut FdSet, w: *mut FdSet, e: *mut FdSet, timeout: *mut TimeVal) -> i32;
    fn timerfd_create(clock: i32, flags: i32) -> i32;
    fn timerfd_settime(fd: i32, flags: i32, new: *const ITimerSpec, old: *mut ITimerSpec) -> i32;
    fn timerfd_gettime(fd: i32, cur: *mut ITimerSpec) -> i32;
    fn __errno_location() -> *mut i32;
}

fn errno() -> i32 {
    unsafe { *__errno_location() }
}

fn check(what: &str, ok: bool) {
    if !ok {
        println!("FAIL: {what} (errno {})", errno());
        std::process::exit(1);
    }
    println!("ok: {what}");
}

fn rd(fd: i32, buf: &mut [u8]) -> isize {
    unsafe { read(fd, buf.as_mut_ptr().cast(), buf.len()) }
}

fn wr(fd: i32, buf: &[u8]) -> isize {
    unsafe { write(fd, buf.as_ptr().cast(), buf.len()) }
}

fn rd_u64(fd: i32) -> Option<u64> {
    let mut b = [0u8; 8];
    (rd(fd, &mut b) == 8).then(|| u64::from_ne_bytes(b))
}

fn make_pipe(flags: i32) -> (i32, i32) {
    let mut fds = [0i32; 2];
    let r = unsafe {
        if flags == 0 {
            pipe(fds.as_mut_ptr())
        } else {
            pipe2(fds.as_mut_ptr(), flags)
        }
    };
    assert_eq!(r, 0, "pipe");
    (fds[0], fds[1])
}

fn wait(ep: i32, max: usize, timeout_ms: i32) -> Vec<(u32, u64)> {
    let mut events = [EpollEvent::default(); 8];
    let n = unsafe { epoll_wait(ep, events.as_mut_ptr(), max as i32, timeout_ms) };
    assert!(n >= 0, "epoll_wait: errno {}", errno());
    events[..n as usize]
        .iter()
        .map(|e| (e.events, e.data))
        .collect()
}

fn ctl(ep: i32, op: i32, fd: i32, events: u32, data: u64) -> i32 {
    let mut e = EpollEvent { events, data };
    unsafe { epoll_ctl(ep, op, fd, &mut e) }
}

fn pipes() {
    let (r, w) = make_pipe(0);
    let mut buf = [0u8; 16];
    check(
        "a pipe carries bytes in order",
        wr(w, b"hello") == 5 && rd(r, &mut buf) == 5 && &buf[..5] == b"hello",
    );
    check(
        "a short read takes what is there",
        wr(w, b"abcdef") == 6 && rd(r, &mut buf[..4]) == 4 && rd(r, &mut buf) == 2,
    );

    // A reader that sleeps until a writer shows up.
    let started = Instant::now();
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        wr(w, b"late")
    });
    let n = rd(r, &mut buf);
    check(
        "a read blocks until there is data",
        n == 4 && started.elapsed() >= Duration::from_millis(30),
    );
    writer.join().unwrap();

    // More than the pipe holds: the writer must block and resume.
    const TOTAL: usize = 1 << 20;
    let writer = thread::spawn(move || {
        let data: Vec<u8> = (0..TOTAL).map(|i| (i % 251) as u8).collect();
        let mut done = 0;
        while done < TOTAL {
            let n = wr(w, &data[done..]);
            if n <= 0 {
                return false;
            }
            done += n as usize;
        }
        unsafe { close(w) };
        true
    });
    let mut got = 0usize;
    let mut good = true;
    let mut big = vec![0u8; 5000];
    loop {
        let n = rd(r, &mut big);
        if n <= 0 {
            good &= n == 0;
            break;
        }
        for &b in &big[..n as usize] {
            good &= b == (got % 251) as u8;
            got += 1;
        }
    }
    check(
        "a megabyte crosses a pipe intact, then end of file",
        writer.join().unwrap() && good && got == TOTAL,
    );
    unsafe { close(r) };

    let (r, w) = make_pipe(O_NONBLOCK);
    check(
        "an empty non-blocking pipe says EAGAIN",
        rd(r, &mut buf) == -1 && errno() == EAGAIN,
    );
    let chunk = [7u8; 4096];
    let mut filled = 0usize;
    while wr(w, &chunk) > 0 {
        filled += 4096;
        assert!(filled < 16 << 20, "the pipe never fills");
    }
    check(
        "a full non-blocking pipe says EAGAIN",
        errno() == EAGAIN && filled >= 4096,
    );
    unsafe { close(r) };
    // Rust's runtime ignores SIGPIPE, so the error is what a program sees.
    check(
        "writing with no reader fails with EPIPE",
        wr(w, b"x") == -1 && errno() == EPIPE,
    );
    unsafe { close(w) };
    check(
        "a closed descriptor is EBADF",
        wr(w, b"x") == -1 && errno() == EBADF,
    );
}

fn eventfds() {
    let fd = unsafe { eventfd(3, O_NONBLOCK) };
    check("eventfd makes a counter", fd >= 0);
    wr(fd, &5u64.to_ne_bytes());
    check("reading takes the whole count", rd_u64(fd) == Some(8));
    check(
        "an empty counter says EAGAIN",
        rd_u64(fd).is_none() && errno() == EAGAIN,
    );
    unsafe { close(fd) };

    let fd = unsafe { eventfd(0, EFD_SEMAPHORE) };
    wr(fd, &2u64.to_ne_bytes());
    check(
        "a semaphore gives one at a time",
        rd_u64(fd) == Some(1) && rd_u64(fd) == Some(1),
    );
    let poster = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        wr(fd, &1u64.to_ne_bytes())
    });
    check("a read blocks until someone posts", rd_u64(fd) == Some(1));
    poster.join().unwrap();
    unsafe { close(fd) };
}

fn timerfds() {
    let fd = unsafe { timerfd_create(CLOCK_MONOTONIC, 0) };
    check("timerfd makes a timer", fd >= 0);
    let once = ITimerSpec {
        interval: TimeSpec::default(),
        value: TimeSpec {
            sec: 0,
            nsec: 20_000_000,
        },
    };
    let started = Instant::now();
    check(
        "it can be armed",
        unsafe { timerfd_settime(fd, 0, &once, std::ptr::null_mut()) } == 0,
    );
    let mut cur = ITimerSpec::default();
    unsafe { timerfd_gettime(fd, &mut cur) };
    check(
        "it reports the time left",
        cur.value.sec == 0 && cur.value.nsec > 0 && cur.value.nsec <= 20_000_000,
    );
    check(
        "a read waits for it to fire",
        rd_u64(fd) == Some(1) && started.elapsed() >= Duration::from_millis(20),
    );

    let every = ITimerSpec {
        interval: TimeSpec {
            sec: 0,
            nsec: 5_000_000,
        },
        value: TimeSpec {
            sec: 0,
            nsec: 5_000_000,
        },
    };
    unsafe { timerfd_settime(fd, 0, &every, std::ptr::null_mut()) };
    thread::sleep(Duration::from_millis(52));
    let n = rd_u64(fd).unwrap_or(0);
    check(
        "a periodic timer counts the periods missed",
        (9..=12).contains(&n),
    );
    let off = ITimerSpec::default();
    unsafe { timerfd_settime(fd, 0, &off, &mut cur) };
    check(
        "disarming reports what was set",
        cur.interval.nsec == 5_000_000,
    );
    let mut p = [PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    }];
    check(
        "a disarmed timer never fires",
        unsafe { poll(p.as_mut_ptr(), 1, 30) } == 0,
    );
    unsafe { close(fd) };
}

fn epolls() {
    let ep = unsafe { epoll_create1(0) };
    check("epoll_create1 makes an instance", ep >= 0);
    let (r, w) = make_pipe(O_NONBLOCK);
    check(
        "a descriptor can be added",
        ctl(ep, EPOLL_CTL_ADD, r, EPOLLIN, 11) == 0,
    );
    check(
        "adding it twice is EEXIST",
        ctl(ep, EPOLL_CTL_ADD, r, EPOLLIN, 11) == -1 && errno() == EEXIST,
    );
    check(
        "changing one that is not there is ENOENT",
        ctl(ep, EPOLL_CTL_MOD, w, EPOLLOUT, 0) == -1 && errno() == ENOENT,
    );
    check(
        "nothing ready: a zero timeout returns at once",
        wait(ep, 8, 0).is_empty(),
    );
    let started = Instant::now();
    let none = wait(ep, 8, 30);
    check(
        "nothing ready: a timeout is honoured",
        none.is_empty() && started.elapsed() >= Duration::from_millis(30),
    );

    wr(w, b"x");
    check(
        "level-triggered: ready as long as there is data",
        wait(ep, 8, 0) == [(EPOLLIN, 11)] && wait(ep, 8, 0) == [(EPOLLIN, 11)],
    );
    let mut buf = [0u8; 64];
    rd(r, &mut buf);
    check("and quiet once it is read", wait(ep, 8, 0).is_empty());

    check(
        "it can be changed to edge-triggered",
        ctl(ep, EPOLL_CTL_MOD, r, EPOLLIN | EPOLLET, 12) == 0,
    );
    wr(w, b"x");
    check(
        "edge-triggered: reported once",
        wait(ep, 8, 0) == [(EPOLLIN, 12)] && wait(ep, 8, 0).is_empty(),
    );
    wr(w, b"y");
    check(
        "and again when more arrives",
        wait(ep, 8, 0) == [(EPOLLIN, 12)],
    );
    rd(r, &mut buf);

    ctl(ep, EPOLL_CTL_MOD, r, EPOLLIN | EPOLLONESHOT, 13);
    wr(w, b"x");
    check(
        "one-shot: reported once and then disabled",
        wait(ep, 8, 0) == [(EPOLLIN, 13)] && wait(ep, 8, 0).is_empty(),
    );
    ctl(ep, EPOLL_CTL_MOD, r, EPOLLIN, 14);
    check("until it is armed again", wait(ep, 8, 0) == [(EPOLLIN, 14)]);
    rd(r, &mut buf);

    // Several sources, and a waiter woken from another thread.
    let ev = unsafe { eventfd(0, O_NONBLOCK) };
    let tf = unsafe { timerfd_create(CLOCK_MONOTONIC, 0) };
    ctl(ep, EPOLL_CTL_ADD, ev, EPOLLIN, 21);
    ctl(ep, EPOLL_CTL_ADD, tf, EPOLLIN, 22);
    ctl(ep, EPOLL_CTL_ADD, w, EPOLLOUT, 23);
    check(
        "a writable pipe is reported",
        wait(ep, 8, 0) == [(EPOLLOUT, 23)],
    );
    ctl(ep, EPOLL_CTL_DEL, w, 0, 0);
    let poster = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        wr(ev, &1u64.to_ne_bytes())
    });
    let started = Instant::now();
    let got = wait(ep, 8, 5000);
    check(
        "a sleeping epoll_wait is woken by another thread",
        got == [(EPOLLIN, 21)] && started.elapsed() < Duration::from_secs(2),
    );
    poster.join().unwrap();
    rd_u64(ev);
    let soon = ITimerSpec {
        interval: TimeSpec::default(),
        value: TimeSpec {
            sec: 0,
            nsec: 10_000_000,
        },
    };
    unsafe { timerfd_settime(tf, 0, &soon, std::ptr::null_mut()) };
    check("and by a timer", wait(ep, 8, 5000) == [(EPOLLIN, 22)]);
    rd_u64(tf);

    wr(w, b"x");
    wr(ev, &1u64.to_ne_bytes());
    let mut both = wait(ep, 8, 0);
    both.sort();
    check(
        "two ready sources come together",
        both == [(EPOLLIN, 14), (EPOLLIN, 21)],
    );
    check("no more than asked for", wait(ep, 1, 0).len() == 1);
    rd(r, &mut buf);
    rd_u64(ev);

    unsafe { close(w) };
    check(
        "the reader learns that the writer left",
        wait(ep, 8, 0) == [(EPOLLHUP, 14)],
    );
    check(
        "a removed descriptor is forgotten",
        ctl(ep, EPOLL_CTL_DEL, r, 0, 0) == 0 && wait(ep, 8, 0).is_empty(),
    );

    // A descriptor closed while registered leaves the set by itself, but
    // only when its last duplicate goes.
    let copy = unsafe { dup(ev) };
    unsafe { close(ev) };
    wr(copy, &1u64.to_ne_bytes());
    check(
        "a duplicate keeps the registration alive",
        wait(ep, 8, 0) == [(EPOLLIN, 21)],
    );
    unsafe { close(copy) };
    check("closing the last one removes it", wait(ep, 8, 0).is_empty());
    unsafe {
        close(tf);
        close(r);
        close(ep);
    }
}

fn polls() {
    let (r, w) = make_pipe(0);
    let mut fds = [
        PollFd {
            fd: r,
            events: POLLIN,
            revents: 0,
        },
        PollFd {
            fd: w,
            events: POLLOUT,
            revents: 0,
        },
    ];
    check(
        "poll: an empty pipe is writable, not readable",
        unsafe { poll(fds.as_mut_ptr(), 2, 0) } == 1
            && fds[0].revents == 0
            && fds[1].revents == POLLOUT,
    );
    let started = Instant::now();
    check(
        "poll: a timeout is honoured",
        unsafe { poll(fds.as_mut_ptr(), 1, 30) } == 0
            && started.elapsed() >= Duration::from_millis(30),
    );
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        wr(w, b"x")
    });
    check(
        "poll: woken when data arrives",
        unsafe { poll(fds.as_mut_ptr(), 1, 5000) } == 1 && fds[0].revents == POLLIN,
    );
    writer.join().unwrap();

    let mut rs = FdSet::of(&[r]);
    let mut ws = FdSet::of(&[w]);
    let n = unsafe {
        select(
            w.max(r) + 1,
            &mut rs,
            &mut ws,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    check(
        "select: both ends are ready",
        n == 2 && rs.has(r) && ws.has(w),
    );
    let mut buf = [0u8; 8];
    rd(r, &mut buf);
    let mut rs = FdSet::of(&[r]);
    let mut tv = TimeVal {
        sec: 0,
        usec: 20_000,
    };
    let started = Instant::now();
    let n = unsafe {
        select(
            r + 1,
            &mut rs,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut tv,
        )
    };
    check(
        "select: a timeout clears the sets",
        n == 0 && !rs.has(r) && started.elapsed() >= Duration::from_millis(20),
    );

    unsafe { close(w) };
    fds[0].revents = 0;
    check(
        "poll: the writer leaving is a hang-up",
        unsafe { poll(fds.as_mut_ptr(), 1, 0) } == 1 && fds[0].revents == POLLHUP,
    );
    unsafe { close(r) };
    fds[0].revents = 0;
    check(
        "poll: a closed descriptor is POLLNVAL",
        unsafe { poll(fds.as_mut_ptr(), 1, 0) } == 1 && fds[0].revents == POLLNVAL,
    );
    let mut skip = [PollFd {
        fd: -1,
        events: POLLIN,
        revents: 0,
    }];
    check(
        "poll: a negative descriptor is skipped",
        unsafe { poll(skip.as_mut_ptr(), 1, 0) } == 0 && skip[0].revents == 0,
    );
}

fn main() {
    pipes();
    eventfds();
    timerfds();
    epolls();
    polls();
    println!("events: ok");
}
