//! Signals as a C library uses them: handlers with `siginfo`, masks,
//! pending signals, an alternate stack, a fault repaired by its handler,
//! interval timers, and system calls interrupted or restarted.
//!
//! Every check prints a line; the last line is `signals: ok`. With `--die`
//! the program sends itself SIGTERM and must end with status 143; with
//! `--segv` it dereferences a bad pointer and must end with status 139.
//!
//! The C library is declared by hand: the test programs have no
//! dependencies, and musl is linked in by `std`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const SIGUSR1: i32 = 10;
const SIGSEGV: i32 = 11;
const SIGUSR2: i32 = 12;
const SIGALRM: i32 = 14;
const SIGTERM: i32 = 15;
const SA_SIGINFO: i32 = 4;
const SA_ONSTACK: i32 = 0x0800_0000;
const SA_RESTART: i32 = 0x1000_0000;
const SIG_BLOCK: i32 = 0;
const SIG_UNBLOCK: i32 = 1;
const SIG_SETMASK: i32 = 2;
const SIG_IGN: usize = 1;
const SIG_DFL: usize = 0;
const EINTR: i32 = 4;
const EAGAIN: i32 = 11;
const ITIMER_REAL: i32 = 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct SigSet([u64; 16]);

#[repr(C)]
struct SigAction {
    handler: usize,
    mask: SigSet,
    flags: i32,
    restorer: usize,
}

/// The start of `siginfo_t` on a 64-bit Linux.
#[repr(C)]
struct SigInfo {
    signo: i32,
    errno: i32,
    code: i32,
    _pad: i32,
    /// `si_addr` for a fault; `si_pid` in its low half for `kill`.
    first: usize,
    _rest: [u64; 13],
}

#[repr(C)]
struct StackT {
    sp: *mut c_void,
    flags: i32,
    size: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TimeSpec {
    sec: i64,
    nsec: i64,
}

#[repr(C)]
#[derive(Default)]
struct ITimerVal {
    interval: [i64; 2],
    value: [i64; 2],
}

unsafe extern "C" {
    fn sigaction(sig: i32, act: *const SigAction, old: *mut SigAction) -> i32;
    fn sigprocmask(how: i32, set: *const SigSet, old: *mut SigSet) -> i32;
    fn pthread_sigmask(how: i32, set: *const SigSet, old: *mut SigSet) -> i32;
    fn sigpending(set: *mut SigSet) -> i32;
    fn sigsuspend(set: *const SigSet) -> i32;
    fn sigtimedwait(set: *const SigSet, info: *mut SigInfo, timeout: *const TimeSpec) -> i32;
    fn sigaltstack(new: *const StackT, old: *mut StackT) -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn raise(sig: i32) -> i32;
    fn getpid() -> i32;
    fn pthread_self() -> usize;
    fn pthread_kill(thread: usize, sig: i32) -> i32;
    fn nanosleep(req: *const TimeSpec, rem: *mut TimeSpec) -> i32;
    fn setitimer(which: i32, new: *const ITimerVal, old: *mut ITimerVal) -> i32;
    fn alarm(seconds: u32) -> u32;
    fn pipe(fds: *mut i32) -> i32;
    fn read(fd: i32, buf: *mut c_void, len: usize) -> isize;
    fn write(fd: i32, buf: *const c_void, len: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64)
    -> *mut c_void;
    fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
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

fn set_of(signals: &[i32]) -> SigSet {
    let mut set = SigSet([0; 16]);
    for &s in signals {
        set.0[0] |= 1 << (s - 1);
    }
    set
}

fn handle(sig: i32, handler: usize, flags: i32) {
    let act = SigAction {
        handler,
        mask: set_of(&[]),
        flags,
        restorer: 0,
    };
    let r = unsafe { sigaction(sig, &act, std::ptr::null_mut()) };
    assert_eq!(r, 0, "sigaction({sig})");
}

fn timer_ms(ms: i64, interval_ms: i64) {
    let t = ITimerVal {
        interval: [0, interval_ms * 1000],
        value: [0, ms * 1000],
    };
    let r = unsafe { setitimer(ITIMER_REAL, &t, std::ptr::null_mut()) };
    assert_eq!(r, 0, "setitimer");
}

static RUNS: AtomicU32 = AtomicU32::new(0);
static LAST_SIGNAL: AtomicI32 = AtomicI32::new(0);
static LAST_CODE: AtomicI32 = AtomicI32::new(-1);
static LAST_FIRST: AtomicUsize = AtomicUsize::new(0);
static DEPTH: AtomicU32 = AtomicU32::new(0);
static MAX_DEPTH: AtomicU32 = AtomicU32::new(0);
static HANDLER_SP: AtomicUsize = AtomicUsize::new(0);
static FAULT_PAGE: AtomicUsize = AtomicUsize::new(0);

extern "C" fn on_info(sig: i32, info: *const SigInfo, _context: *mut c_void) {
    let depth = DEPTH.fetch_add(1, Ordering::SeqCst) + 1;
    MAX_DEPTH.fetch_max(depth, Ordering::SeqCst);
    let info = unsafe { &*info };
    LAST_SIGNAL.store(sig, Ordering::SeqCst);
    LAST_CODE.store(info.code, Ordering::SeqCst);
    LAST_FIRST.store(info.first, Ordering::SeqCst);
    let local = 0u8;
    HANDLER_SP.store(&local as *const u8 as usize, Ordering::SeqCst);
    // Use the floating-point registers: the interrupted code must find
    // its own values back.
    let mut x = std::hint::black_box(3.25f64);
    for _ in 0..50 {
        x = (x * 1.5).sqrt();
    }
    std::hint::black_box(x);
    if RUNS.fetch_add(1, Ordering::SeqCst) == 0 && sig == SIGUSR2 {
        // The signal is blocked while its handler runs: this one must be
        // delivered after the handler returns, not inside it.
        unsafe { raise(SIGUSR2) };
    }
    DEPTH.fetch_sub(1, Ordering::SeqCst);
}

extern "C" fn on_plain(sig: i32) {
    LAST_SIGNAL.store(sig, Ordering::SeqCst);
    RUNS.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn on_fault(_sig: i32, info: *const SigInfo, _context: *mut c_void) {
    let addr = unsafe { (*info).first };
    LAST_FIRST.store(addr, Ordering::SeqCst);
    LAST_CODE.store(unsafe { (*info).code }, Ordering::SeqCst);
    RUNS.fetch_add(1, Ordering::SeqCst);
    // Repair the fault: the instruction runs again when the handler returns.
    let page = FAULT_PAGE.load(Ordering::SeqCst);
    if addr & !0xfff != page || unsafe { mprotect(page as *mut c_void, 4096, 3) } != 0 {
        std::process::exit(3);
    }
}

fn reset() {
    RUNS.store(0, Ordering::SeqCst);
    LAST_SIGNAL.store(0, Ordering::SeqCst);
    LAST_CODE.store(-1, Ordering::SeqCst);
    MAX_DEPTH.store(0, Ordering::SeqCst);
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--die") => {
            println!("signals: sending SIGTERM to myself");
            unsafe { kill(getpid(), SIGTERM) };
            thread::sleep(Duration::from_secs(5));
            println!("FAIL: still alive after SIGTERM");
            std::process::exit(1);
        }
        Some("--segv") => {
            // Rust's runtime installs a SIGSEGV handler to report stack
            // overflows; it must pass this fault on and die of it.
            println!("signals: reading a bad address");
            let p = std::hint::black_box(0x10usize) as *const u8;
            println!("FAIL: read {}", unsafe { p.read_volatile() });
            std::process::exit(1);
        }
        _ => {}
    }
    let pid = unsafe { getpid() };

    // A handler with siginfo, and floating point across it.
    handle(SIGUSR1, on_info as *const () as usize, SA_SIGINFO);
    let mut x = std::hint::black_box(1.75f64);
    x *= 4.0;
    check(
        "kill to oneself succeeds",
        unsafe { kill(pid, SIGUSR1) } == 0,
    );
    x += 0.125;
    check(
        "the handler ran before kill returned",
        RUNS.load(Ordering::SeqCst) == 1,
    );
    check(
        "the handler got the signal number",
        LAST_SIGNAL.load(Ordering::SeqCst) == SIGUSR1,
    );
    check(
        "siginfo says who sent it",
        LAST_CODE.load(Ordering::SeqCst) == 0
            && LAST_FIRST.load(Ordering::SeqCst) as u32 == pid as u32,
    );
    check("floating point survives a handler", x == 7.125);

    // A blocked signal waits.
    reset();
    let mut old = set_of(&[]);
    check(
        "a signal can be blocked",
        unsafe { sigprocmask(SIG_BLOCK, &set_of(&[SIGUSR1]), &mut old) } == 0,
    );
    unsafe { kill(pid, SIGUSR1) };
    let mut pending = set_of(&[]);
    unsafe { sigpending(&mut pending) };
    check(
        "a blocked signal is pending, not delivered",
        RUNS.load(Ordering::SeqCst) == 0 && pending.0[0] == set_of(&[SIGUSR1]).0[0],
    );
    unsafe { sigprocmask(SIG_UNBLOCK, &set_of(&[SIGUSR1]), std::ptr::null_mut()) };
    check("unblocking delivers it", RUNS.load(Ordering::SeqCst) == 1);
    unsafe { sigpending(&mut pending) };
    check("nothing is pending afterwards", pending.0[0] == 0);

    // A signal is blocked inside its own handler.
    reset();
    handle(SIGUSR2, on_info as *const () as usize, SA_SIGINFO);
    unsafe { raise(SIGUSR2) };
    check(
        "a signal raised in its handler runs after it",
        RUNS.load(Ordering::SeqCst) == 2 && MAX_DEPTH.load(Ordering::SeqCst) == 1,
    );
    let mut now = set_of(&[]);
    unsafe { sigprocmask(SIG_SETMASK, std::ptr::null(), &mut now) };
    check("the mask is restored after the handler", now.0[0] == 0);

    // An ignored signal does nothing.
    reset();
    handle(SIGUSR1, SIG_IGN, 0);
    unsafe { kill(pid, SIGUSR1) };
    check(
        "an ignored signal is dropped",
        RUNS.load(Ordering::SeqCst) == 0,
    );

    // An alternate stack.
    reset();
    const ALT: usize = 64 * 1024;
    let alt = vec![0u8; ALT].leak();
    let st = StackT {
        sp: alt.as_mut_ptr().cast(),
        flags: 0,
        size: ALT,
    };
    check(
        "sigaltstack accepts a stack",
        unsafe { sigaltstack(&st, std::ptr::null_mut()) } == 0,
    );
    handle(
        SIGUSR1,
        on_info as *const () as usize,
        SA_SIGINFO | SA_ONSTACK,
    );
    unsafe { raise(SIGUSR1) };
    let sp = HANDLER_SP.load(Ordering::SeqCst);
    let base = alt.as_ptr() as usize;
    check(
        "the handler ran on the alternate stack",
        RUNS.load(Ordering::SeqCst) == 1 && sp >= base && sp < base + ALT,
    );
    handle(SIGUSR1, on_info as *const () as usize, SA_SIGINFO);
    unsafe { raise(SIGUSR1) };
    let sp = HANDLER_SP.load(Ordering::SeqCst);
    check(
        "without SA_ONSTACK it runs on the thread's stack",
        !(sp >= base && sp < base + ALT),
    );

    // A fault the handler repairs.
    reset();
    let page = unsafe { mmap(std::ptr::null_mut(), 4096, 0, 0x22, -1, 0) };
    check("a page without access can be mapped", page as isize != -1);
    FAULT_PAGE.store(page as usize, Ordering::SeqCst);
    handle(
        SIGSEGV,
        on_fault as *const () as usize,
        SA_SIGINFO | SA_ONSTACK,
    );
    let p = (page as usize + 0x123) as *mut u8;
    unsafe { p.write_volatile(0x5a) };
    check(
        "a fault reaches its handler with the address",
        RUNS.load(Ordering::SeqCst) == 1 && LAST_FIRST.load(Ordering::SeqCst) == p as usize,
    );
    check(
        "the fault says the page was protected",
        LAST_CODE.load(Ordering::SeqCst) == 2,
    );
    check(
        "the faulting instruction ran again",
        unsafe { p.read_volatile() } == 0x5a,
    );
    handle(SIGSEGV, SIG_DFL, 0);

    // An interval timer interrupts a sleep.
    reset();
    handle(SIGALRM, on_plain as *const () as usize, 0);
    timer_ms(20, 0);
    let started = Instant::now();
    let mut rem = TimeSpec::default();
    let r = unsafe { nanosleep(&TimeSpec { sec: 5, nsec: 0 }, &mut rem) };
    let took = started.elapsed();
    check(
        "a timer signal interrupts nanosleep",
        r == -1 && errno() == EINTR && RUNS.load(Ordering::SeqCst) == 1,
    );
    check(
        "the sleep ended when the timer fired",
        took >= Duration::from_millis(20) && took < Duration::from_secs(2),
    );
    check(
        "nanosleep reports the time left",
        rem.sec >= 3 && rem.sec <= 4,
    );

    // A periodic timer.
    reset();
    timer_ms(5, 5);
    let started = Instant::now();
    while RUNS.load(Ordering::SeqCst) < 10 && started.elapsed() < Duration::from_secs(5) {
        std::hint::spin_loop();
    }
    timer_ms(0, 0);
    let took = started.elapsed();
    check(
        "a periodic timer fires again and again",
        RUNS.load(Ordering::SeqCst) >= 10 && took >= Duration::from_millis(45),
    );
    let after = RUNS.load(Ordering::SeqCst);
    thread::sleep(Duration::from_millis(30));
    check(
        "a disarmed timer stays quiet",
        RUNS.load(Ordering::SeqCst) == after,
    );
    check("alarm reports no earlier alarm", unsafe { alarm(0) } == 0);

    // sigsuspend waits for a signal that is otherwise blocked.
    reset();
    unsafe { sigprocmask(SIG_BLOCK, &set_of(&[SIGALRM]), std::ptr::null_mut()) };
    timer_ms(10, 0);
    thread::sleep(Duration::from_millis(30));
    check(
        "the blocked timer signal waits",
        RUNS.load(Ordering::SeqCst) == 0,
    );
    let r = unsafe { sigsuspend(&set_of(&[])) };
    check(
        "sigsuspend lets it in and returns EINTR",
        r == -1 && errno() == EINTR && RUNS.load(Ordering::SeqCst) == 1,
    );
    unsafe { sigprocmask(SIG_SETMASK, std::ptr::null(), &mut now) };
    check(
        "sigsuspend restores the mask",
        now.0[0] == set_of(&[SIGALRM]).0[0],
    );
    unsafe { sigprocmask(SIG_UNBLOCK, &set_of(&[SIGALRM]), std::ptr::null_mut()) };

    // sigtimedwait takes a blocked signal without running a handler.
    reset();
    handle(SIGUSR1, on_plain as *const () as usize, 0);
    unsafe { sigprocmask(SIG_BLOCK, &set_of(&[SIGUSR1]), std::ptr::null_mut()) };
    let short = TimeSpec {
        sec: 0,
        nsec: 10_000_000,
    };
    let mut info: SigInfo = unsafe { std::mem::zeroed() };
    let r = unsafe { sigtimedwait(&set_of(&[SIGUSR1]), &mut info, &short) };
    check(
        "sigtimedwait times out with EAGAIN",
        r == -1 && errno() == EAGAIN,
    );
    let sender = thread::spawn(move || {
        // Threads of the test keep the signal blocked, so that it can
        // only go to the one waiting for it.
        thread::sleep(Duration::from_millis(20));
        unsafe { kill(pid, SIGUSR1) };
    });
    let long = TimeSpec { sec: 5, nsec: 0 };
    let r = unsafe { sigtimedwait(&set_of(&[SIGUSR1]), &mut info, &long) };
    sender.join().unwrap();
    check(
        "sigtimedwait returns the signal",
        r == SIGUSR1 && info.signo == SIGUSR1 && info.first as u32 == pid as u32,
    );
    check(
        "and its handler did not run",
        RUNS.load(Ordering::SeqCst) == 0,
    );
    unsafe { sigprocmask(SIG_UNBLOCK, &set_of(&[SIGUSR1]), std::ptr::null_mut()) };
    check("nor does it afterwards", RUNS.load(Ordering::SeqCst) == 0);

    // A signal to one thread interrupts its blocking read, or lets it
    // restart, as the handler's flags say.
    for restart in [false, true] {
        reset();
        handle(
            SIGUSR1,
            on_plain as *const () as usize,
            if restart { SA_RESTART } else { 0 },
        );
        let mut fds = [0i32; 2];
        check("a pipe can be made", unsafe { pipe(fds.as_mut_ptr()) } == 0);
        let (rd, wr) = (fds[0], fds[1]);
        let target = std::sync::Arc::new(AtomicUsize::new(0));
        let t2 = target.clone();
        let reader = thread::spawn(move || {
            t2.store(unsafe { pthread_self() }, Ordering::SeqCst);
            let mut byte = 0u8;
            let n = unsafe { read(rd, (&mut byte as *mut u8).cast(), 1) };
            (n, errno(), byte)
        });
        while target.load(Ordering::SeqCst) == 0 {
            thread::yield_now();
        }
        // Give the reader time to block.
        thread::sleep(Duration::from_millis(30));
        check(
            "pthread_kill succeeds",
            unsafe { pthread_kill(target.load(Ordering::SeqCst), SIGUSR1) } == 0,
        );
        thread::sleep(Duration::from_millis(30));
        check(
            "the handler ran in the sleeping thread",
            RUNS.load(Ordering::SeqCst) == 1,
        );
        if restart {
            check("the reader is still reading", !reader.is_finished());
            check(
                "a byte can be written",
                unsafe { write(wr, b"k".as_ptr().cast(), 1) } == 1,
            );
            let (n, _, byte) = reader.join().unwrap();
            check(
                "with SA_RESTART the read goes on and gets the byte",
                n == 1 && byte == b'k',
            );
        } else {
            let (n, e, _) = reader.join().unwrap();
            check(
                "without SA_RESTART the read fails with EINTR",
                n == -1 && e == EINTR,
            );
        }
        unsafe {
            close(rd);
            close(wr);
        }
    }

    // A signal to the process goes to a thread that has it unblocked.
    reset();
    handle(SIGUSR2, on_plain as *const () as usize, 0);
    unsafe { pthread_sigmask(SIG_BLOCK, &set_of(&[SIGUSR2]), std::ptr::null_mut()) };
    let helper = thread::spawn(|| {
        unsafe { pthread_sigmask(SIG_UNBLOCK, &set_of(&[SIGUSR2]), std::ptr::null_mut()) };
        let started = Instant::now();
        while RUNS.load(Ordering::SeqCst) == 0 && started.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(1));
        }
    });
    thread::sleep(Duration::from_millis(20));
    unsafe { kill(pid, SIGUSR2) };
    helper.join().unwrap();
    check(
        "a process signal finds the thread that accepts it",
        RUNS.load(Ordering::SeqCst) == 1,
    );
    unsafe { pthread_sigmask(SIG_UNBLOCK, &set_of(&[SIGUSR2]), std::ptr::null_mut()) };

    println!("signals: ok");
}
