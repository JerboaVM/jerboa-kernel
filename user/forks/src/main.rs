//! `fork` as a program that never calls `exec` uses it: a copy of the
//! process with its own memory and the same open files, which the parent
//! waits for, signals and outlives.
//!
//! Every check prints a line; the last line is `forks: ok`. With `--off`
//! the program expects a kernel that refuses to make processes; with
//! `--limit N`, one that makes N at most with the first. `DIR`, when
//! given, is a directory for a file two processes write through one
//! descriptor.
//!
//! The C library is declared by hand: the test programs have no
//! dependencies, and musl is linked in by `std`.

use std::ffi::{CString, c_void};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

const SIGKILL: i32 = 9;
const SIGUSR1: i32 = 10;
const SIGSEGV: i32 = 11;
const SIGTERM: i32 = 15;
const SIGCHLD: i32 = 17;
const SA_SIGINFO: i32 = 4;
const SA_RESTART: i32 = 0x1000_0000;
const SIG_IGN: usize = 1;
const SIG_DFL: usize = 0;
const EAGAIN: i32 = 11;
const ECHILD: i32 = 10;
const ENOSYS: i32 = 38;
const ESRCH: i32 = 3;
const EPERM: i32 = 1;
const WNOHANG: i32 = 1;
const WEXITED: i32 = 4;
const WNOWAIT: i32 = 0x0100_0000;
const P_PID: i32 = 1;
const CLD_EXITED: i32 = 1;
const CLD_KILLED: i32 = 2;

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

/// `siginfo_t` as `SIGCHLD` fills it on a 64-bit Linux.
#[repr(C)]
struct SigInfo {
    signo: i32,
    errno: i32,
    code: i32,
    _pad: i32,
    pid: i32,
    uid: u32,
    status: i32,
    _rest: [u32; 25],
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

/// The start of `struct signalfd_siginfo`.
#[repr(C)]
struct SignalRecord {
    signo: u32,
    errno: i32,
    code: i32,
    pid: u32,
    _rest: [u8; 112],
}

#[repr(C)]
struct SysInfo {
    uptime: i64,
    loads: [u64; 3],
    totalram: u64,
    freeram: u64,
    _rest: [u8; 64],
}

unsafe extern "C" {
    fn fork() -> i32;
    fn _exit(code: i32) -> !;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn waitid(kind: i32, id: u32, info: *mut SigInfo, options: i32) -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn getpid() -> i32;
    fn getppid() -> i32;
    fn getpgid(pid: i32) -> i32;
    fn getsid(pid: i32) -> i32;
    fn setsid() -> i32;
    fn setpgid(pid: i32, pgid: i32) -> i32;
    fn pipe(fds: *mut i32) -> i32;
    fn read(fd: i32, buf: *mut c_void, len: usize) -> isize;
    fn write(fd: i32, buf: *const c_void, len: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn open(path: *const std::ffi::c_char, flags: i32, mode: u32) -> i32;
    fn pause() -> i32;
    fn sigaction(sig: i32, new: *const SigAction, old: *mut SigAction) -> i32;
    fn sysinfo(info: *mut SysInfo) -> i32;
    fn usleep(micros: u32) -> i32;
    fn signalfd(fd: i32, mask: *const SigSet, flags: i32) -> i32;
    fn sigprocmask(how: i32, set: *const SigSet, old: *mut SigSet) -> i32;
    fn poll(fds: *mut PollFd, count: u64, timeout: i32) -> i32;
    fn getuid() -> u32;
    fn geteuid() -> u32;
    fn getgid() -> u32;
    fn setuid(uid: u32) -> i32;
    fn setgroups(count: usize, list: *const u32) -> i32;
    fn __errno_location() -> *mut i32;
    fn syscall(number: i64, ...) -> i64;
}

const SYS_PIDFD_OPEN: i64 = 434;
#[cfg(target_arch = "x86_64")]
const SYS: (i64, i64, i64, i64) = (140, 141, 144, 145);
#[cfg(target_arch = "aarch64")]
const SYS: (i64, i64, i64, i64) = (141, 140, 119, 120);

/// A copy keeps its parent's nice value, and its policy unless the
/// parent asked for the normal one in its copies.
fn scheduling_in_copies() {
    let (getpriority, setpriority, setscheduler, getscheduler) = SYS;
    const SCHED_FIFO: i64 = 1;
    const RESET_ON_FORK: i64 = 0x4000_0000;
    let priority = Box::into_raw(Box::new(10i32));
    // SAFETY: numbers, and a priority the box holds until the end.
    let set = unsafe {
        syscall(setpriority, 0i64, 0i64, 5i64) == 0
            && syscall(setscheduler, 0i64, SCHED_FIFO, priority as i64) == 0
    };
    // 20 - nice: 15 for nice 5.
    let child = spawn(|| unsafe {
        (syscall(getpriority, 0i64, 0i64) == 15 && syscall(getscheduler, 0i64) == SCHED_FIFO) as i32
    });
    let kept = wait_for(child) == (1, 0);
    let reset = unsafe {
        syscall(
            setscheduler,
            0i64,
            SCHED_FIFO | RESET_ON_FORK,
            priority as i64,
        )
    } == 0;
    let child = spawn(|| unsafe { (syscall(getscheduler, 0i64) == 0) as i32 });
    let normal = wait_for(child) == (1, 0);
    // SAFETY: back as it was, and the box freed.
    unsafe {
        *priority = 0;
        syscall(setscheduler, 0i64, 0i64, priority as i64);
        syscall(setpriority, 0i64, 0i64, 0i64);
        drop(Box::from_raw(priority));
    }
    check(
        "a copy keeps the nice value and the policy, but not with SCHED_RESET_ON_FORK",
        set && kept && reset && normal,
    );
}
const SYS_PIDFD_SEND_SIGNAL: i64 = 424;
const P_PIDFD: i32 = 3;

fn pidfd_open(pid: i32) -> i32 {
    // SAFETY: numbers only.
    unsafe { syscall(SYS_PIDFD_OPEN, i64::from(pid), 0i64) as i32 }
}

fn pidfd_send_signal(fd: i32, sig: i32) -> i64 {
    // SAFETY: numbers only; no siginfo.
    unsafe {
        syscall(
            SYS_PIDFD_SEND_SIGNAL,
            i64::from(fd),
            i64::from(sig),
            0i64,
            0i64,
        )
    }
}

/// Processes by descriptor, as Go 1.23 and later use them to wait for
/// and signal what they start.
fn pidfds() {
    // The checks Go makes on itself at start: a descriptor of itself,
    // which waitid refuses with ECHILD, and a signal 0 through it.
    // SAFETY: plain calls.
    let own = pidfd_open(unsafe { getpid() });
    check("pidfd_open names this process", own >= 0);
    // SAFETY: as above.
    let waited = unsafe { waitid(P_PIDFD, own as u32, std::ptr::null_mut(), WEXITED | WNOHANG) };
    check(
        "waitid through it is ECHILD: no process is its own child",
        waited == -1 && errno() == ECHILD,
    );
    check(
        "a signal 0 through it is taken",
        pidfd_send_signal(own, 0) == 0,
    );

    let (r, w) = make_pipe();
    let child = spawn(|| {
        let mut byte = [0u8; 1];
        get(r, &mut byte);
        5
    });
    let fd = pidfd_open(child);
    let mut ready = PollFd {
        fd,
        events: 1,
        revents: 0,
    };
    // SAFETY: one PollFd of this function.
    check(
        "a running child's descriptor is not readable",
        fd >= 0 && unsafe { poll(&mut ready, 1, 0) } == 0,
    );
    put(w, b"x");
    // SAFETY: an info of this function.
    let mut info: SigInfo = unsafe { std::mem::zeroed() };
    let ended = unsafe { waitid(P_PIDFD, fd as u32, &mut info, WEXITED) };
    check(
        "waitid through it gives the child's end",
        ended == 0 && info.pid == child && info.code == CLD_EXITED && info.status == 5,
    );
    check(
        "after which it names nobody",
        pidfd_send_signal(fd, SIGTERM) == -1 && errno() == ESRCH,
    );

    let sleeper = spawn(|| {
        // SAFETY: waits for a signal.
        unsafe { pause() };
        0
    });
    let fd = pidfd_open(sleeper);
    check(
        "a signal through a descriptor ends the child",
        pidfd_send_signal(fd, SIGTERM) == 0 && wait_for(sleeper) == (0, SIGTERM),
    );
    // The C library blocks every signal around a fork: one that comes as the
    // child unblocks them is not lost.
    for n in 0..1000 {
        let child = spawn(|| {
            // SAFETY: waits for a signal.
            unsafe { pause() };
            0
        });
        for _ in 0..(n % 40) * 50 {
            std::hint::spin_loop();
        }
        // SAFETY: plain call.
        assert_eq!(unsafe { kill(child, SIGTERM) }, 0);
        assert_eq!(wait_for(child), (0, SIGTERM));
    }
    println!("forks: a signal is not lost to a child that just began");
    check(
        "a process that is not there has no descriptor",
        pidfd_open(999_999) == -1 && errno() == ESRCH,
    );
    // SAFETY: descriptors of this function.
    unsafe {
        close(own);
        close(fd);
        close(r);
        close(w);
    }
}

fn errno() -> i32 {
    // SAFETY: the C library's own thread-local.
    unsafe { *__errno_location() }
}

fn check(what: &str, ok: bool) {
    if !ok {
        println!("forks: FAILED: {what} (errno {})", errno());
        std::process::exit(1);
    }
    println!("forks: {what}");
}

/// A copy of the process that runs `child` and ends with what it returns.
fn spawn(child: impl FnOnce() -> i32) -> i32 {
    // SAFETY: the copy runs `child` and leaves without unwinding into
    // what the parent was doing.
    match unsafe { fork() } {
        0 => {
            let code = child();
            // SAFETY: ends the copy at once, with no handlers of `exit`.
            unsafe { _exit(code) }
        }
        pid => pid,
    }
}

/// How `pid` ended: `(exit code, signal)`.
fn wait_for(pid: i32) -> (i32, i32) {
    let mut status = 0;
    // SAFETY: `status` is this function's own.
    let got = unsafe { waitpid(pid, &mut status, 0) };
    if got != pid {
        println!("forks: FAILED: waitpid({pid}) = {got}, errno {}", errno());
        std::process::exit(1);
    }
    ((status >> 8) & 0xff, status & 0x7f)
}

fn make_pipe() -> (i32, i32) {
    let mut fds = [0i32; 2];
    // SAFETY: two descriptors fit.
    assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
    (fds[0], fds[1])
}

fn put(fd: i32, bytes: &[u8]) -> bool {
    // SAFETY: `bytes` is valid for its length.
    unsafe { write(fd, bytes.as_ptr().cast(), bytes.len()) == bytes.len() as isize }
}

fn get(fd: i32, buf: &mut [u8]) -> isize {
    // SAFETY: `buf` is valid for its length.
    unsafe { read(fd, buf.as_mut_ptr().cast(), buf.len()) }
}

fn set_action(sig: i32, handler: usize, flags: i32) {
    let action = SigAction {
        handler,
        mask: SigSet([0; 16]),
        flags,
        restorer: 0,
    };
    // SAFETY: a complete action; the handlers only touch atomics.
    assert_eq!(unsafe { sigaction(sig, &action, std::ptr::null_mut()) }, 0);
}

static CHILD_PID: AtomicI32 = AtomicI32::new(0);
static CHILD_STATUS: AtomicI32 = AtomicI32::new(-1);
static CHILD_CODE: AtomicI32 = AtomicI32::new(0);
static CHILDREN: AtomicU32 = AtomicU32::new(0);
static USR1: AtomicU32 = AtomicU32::new(0);

extern "C" fn on_child(_sig: i32, info: *const SigInfo, _ctx: *const c_void) {
    // SAFETY: the kernel hands a complete `siginfo_t`.
    let info = unsafe { &*info };
    CHILD_PID.store(info.pid, Ordering::SeqCst);
    CHILD_STATUS.store(info.status, Ordering::SeqCst);
    CHILD_CODE.store(info.code, Ordering::SeqCst);
    CHILDREN.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn on_usr1(_sig: i32) {
    USR1.fetch_add(1, Ordering::SeqCst);
}

fn free_pages() -> u64 {
    // SAFETY: zeroes are a valid `SysInfo`, and the kernel fills it.
    let mut info: SysInfo = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    assert_eq!(unsafe { sysinfo(&mut info) }, 0);
    info.freeram / 4096
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--off") {
        // SAFETY: a refused `fork` makes nothing.
        let pid = unsafe { fork() };
        if pid == 0 {
            // SAFETY: a copy that should not exist leaves at once.
            unsafe { _exit(0) };
        }
        check(
            "without the capability fork is ENOSYS",
            pid == -1 && errno() == ENOSYS,
        );
        println!("forks: ok");
        return;
    }
    if args.first().is_some_and(|a| a == "--limit") {
        let limit: usize = args[1].parse().unwrap();
        let (hold_r, hold_w) = make_pipe();
        let mut made = Vec::new();
        loop {
            // SAFETY: the copy waits for the pipe to close and leaves.
            let pid = unsafe { fork() };
            if pid == 0 {
                // SAFETY: descriptors of this copy.
                unsafe { close(hold_w) };
                let mut byte = [0u8; 1];
                get(hold_r, &mut byte);
                // SAFETY: as in `spawn`.
                unsafe { _exit(0) };
            }
            if pid < 0 {
                break;
            }
            made.push(pid);
            if made.len() > limit + 8 {
                break;
            }
        }
        check(
            "at the limit fork is EAGAIN",
            made.len() == limit - 1 && errno() == EAGAIN,
        );
        // SAFETY: this process's descriptor.
        unsafe { close(hold_w) };
        for pid in &made {
            assert_eq!(wait_for(*pid), (0, 0));
        }
        let again = spawn(|| 3);
        check(
            "and works again when one has been waited for",
            again > 0 && wait_for(again) == (3, 0),
        );
        println!("forks: ok");
        return;
    }
    let dir = args.first().cloned();

    // A copy, its identity and its end.
    let me = unsafe { getpid() };
    let (r, w) = make_pipe();
    let child = spawn(|| {
        // SAFETY: plain calls.
        let ids = unsafe { [getpid(), getppid()] };
        let bytes: Vec<u8> = ids.iter().flat_map(|i| i.to_le_bytes()).collect();
        if put(w, &bytes) { 7 } else { 99 }
    });
    let mut bytes = [0u8; 8];
    check(
        "the copy runs and says who it is",
        child > 0 && get(r, &mut bytes) == 8,
    );
    let said = [
        i32::from_le_bytes(bytes[..4].try_into().unwrap()),
        i32::from_le_bytes(bytes[4..].try_into().unwrap()),
    ];
    check(
        "it has its own identifier and this process for parent",
        said == [child, me] && child != me,
    );
    check("its exit code reaches waitpid", wait_for(child) == (7, 0));
    // SAFETY: plain calls.
    check(
        "with no children left waitpid is ECHILD",
        unsafe { waitpid(-1, std::ptr::null_mut(), 0) } == -1 && errno() == ECHILD,
    );

    // Memory: each has its own from the fork on.
    let mut heap = vec![1u8; 1 << 20];
    let mut stack = [5u64; 64];
    let (to_child, child_go) = (make_pipe(), make_pipe());
    let child = spawn(|| {
        let mut byte = [0u8; 1];
        // Changed here first, then looked at after the parent changed its own.
        heap[4096 * 3] = 2;
        stack[7] = 6;
        put(child_go.1, b"x");
        get(to_child.0, &mut byte);
        let own = heap[4096 * 3] == 2 && stack[7] == 6;
        let untouched =
            heap[4096 * 9] == 1 && heap.iter().filter(|b| **b == 1).count() == (1 << 20) - 1;
        if own && untouched { 0 } else { 1 }
    });
    let mut byte = [0u8; 1];
    get(child_go.0, &mut byte);
    let unseen = heap[4096 * 3] == 1 && stack[7] == 5;
    heap[4096 * 9] = 3;
    stack[7] = 9;
    put(to_child.1, b"x");
    check("what the copy writes the parent does not see", unseen);
    check(
        "and what the parent writes the copy does not see",
        wait_for(child) == (0, 0) && heap[4096 * 9] == 3 && stack[7] == 9,
    );

    // Open files: the same ones, positions included.
    if let Some(dir) = &dir {
        std::fs::create_dir_all(dir).unwrap();
        let path = CString::new(format!("{dir}/forks.shared")).unwrap();
        // O_CREAT | O_TRUNC | O_RDWR
        // SAFETY: a valid path.
        let fd = unsafe { open(path.as_ptr(), 0o100 | 0o1000 | 0o2, 0o644) };
        check("a file is open", fd >= 0);
        let child = spawn(|| if put(fd, b"child ") { 0 } else { 1 });
        assert_eq!(wait_for(child), (0, 0));
        put(fd, b"parent");
        let text = std::fs::read_to_string(format!("{dir}/forks.shared")).unwrap();
        check(
            "parent and copy write through one position",
            text == "child parent",
        );
        // SAFETY: this process's descriptor.
        unsafe { close(fd) };
    }
    // A descriptor the copy closes stays open here.
    let child = spawn(|| {
        // SAFETY: the copy's own table.
        unsafe { close(w) };
        0
    });
    assert_eq!(wait_for(child), (0, 0));
    check("closing in the copy closes nothing here", put(w, b"still"));
    let mut five = [0u8; 5];
    get(r, &mut five);

    // SIGCHLD says who ended and how.
    set_action(
        SIGCHLD,
        on_child as *const () as usize,
        SA_SIGINFO | SA_RESTART,
    );
    let child = spawn(|| 42);
    while CHILDREN.load(Ordering::SeqCst) == 0 {
        // SAFETY: plain call.
        unsafe { usleep(1000) };
    }
    check(
        "SIGCHLD names the child and its exit code",
        CHILD_PID.load(Ordering::SeqCst) == child
            && CHILD_STATUS.load(Ordering::SeqCst) == 42
            && CHILD_CODE.load(Ordering::SeqCst) == CLD_EXITED,
    );
    // Still to be waited for: looked at without taking it, then taken.
    // SAFETY: zeroes are a valid `SigInfo`.
    let mut info: SigInfo = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is this function's own.
    let peeked = unsafe { waitid(P_PID, child as u32, &mut info, WEXITED | WNOWAIT) };
    check(
        "waitid looks at it without taking it",
        peeked == 0 && info.pid == child && info.status == 42 && info.code == CLD_EXITED,
    );
    check("and waitpid still finds it", wait_for(child) == (42, 0));

    // A signal to a copy: handled, then fatal.
    let (r2, w2) = make_pipe();
    let before = CHILDREN.load(Ordering::SeqCst);
    let child = spawn(|| {
        set_action(SIGUSR1, on_usr1 as *const () as usize, 0);
        put(w2, b"r");
        while USR1.load(Ordering::SeqCst) == 0 {
            // SAFETY: plain call.
            unsafe { pause() };
        }
        put(w2, b"h");
        loop {
            // SAFETY: plain call.
            unsafe { pause() };
        }
    });
    get(r2, &mut byte);
    let mut status = 0;
    // SAFETY: plain calls.
    check(
        "a running child is not there for WNOHANG",
        unsafe { waitpid(child, &mut status, WNOHANG) } == 0,
    );
    // SAFETY: plain calls.
    check(
        "kill reaches the copy",
        unsafe { kill(child, SIGUSR1) } == 0,
    );
    get(r2, &mut byte);
    check(
        "its handler ran there and not here",
        byte[0] == b'h' && USR1.load(Ordering::SeqCst) == 0,
    );
    // SAFETY: plain calls.
    unsafe { kill(child, SIGTERM) };
    check(
        "a signal nobody handles ends it",
        wait_for(child) == (0, SIGTERM),
    );
    while CHILDREN.load(Ordering::SeqCst) == before {
        // SAFETY: plain call.
        unsafe { usleep(1000) };
    }
    check(
        "and SIGCHLD says it was killed",
        CHILD_CODE.load(Ordering::SeqCst) == CLD_KILLED
            && CHILD_STATUS.load(Ordering::SeqCst) == SIGTERM,
    );
    // SAFETY: plain calls.
    check(
        "kill of nobody is ESRCH",
        unsafe { kill(child, 0) } == -1 && errno() == ESRCH,
    );

    // A fault in the copy is the copy's.
    let child = spawn(|| {
        // SAFETY: none; the write is the test.
        unsafe { std::ptr::write_volatile(8 as *mut u8, 1) };
        0
    });
    check(
        "a bad pointer kills only the copy",
        wait_for(child) == (0, SIGSEGV),
    );

    // Sessions and groups.
    // SAFETY: plain calls.
    let (group, session) = unsafe { (getpgid(0), getsid(0)) };
    check(
        "the first process leads its group and session",
        group == me && session == me && unsafe { setsid() } == -1 && errno() == EPERM,
    );
    let (r3, w3) = make_pipe();
    let leader = spawn(|| {
        // SAFETY: plain calls.
        let sid = unsafe { setsid() };
        let member = spawn(|| {
            put(w3, b"m");
            loop {
                // SAFETY: plain call.
                unsafe { pause() };
            }
        });
        let _ = member;
        // SAFETY: plain calls.
        let ok = sid == unsafe { getpid() } && unsafe { getpgid(0) } == sid;
        put(w3, if ok { b"l" } else { b"?" });
        loop {
            // SAFETY: plain call.
            unsafe { pause() };
        }
    });
    let mut two = [0u8; 2];
    get(r3, &mut two[..1]);
    get(r3, &mut two[1..]);
    two.sort();
    // SAFETY: plain calls.
    check(
        "a copy starts a session and a group of its own",
        &two == b"lm"
            && unsafe { getpgid(leader) } == leader
            && unsafe { getsid(leader) } == leader,
    );
    // SAFETY: plain calls.
    check(
        "a signal to the group reaches its members and nobody else",
        unsafe { kill(-leader, SIGKILL) } == 0 && wait_for(leader) == (0, SIGKILL),
    );
    // The member was the leader's child: it is this process's now.
    let mut status = 0;
    // SAFETY: plain calls.
    let orphan = unsafe { waitpid(-1, &mut status, 0) };
    check(
        "a child whose parent ended is waited for by the first process",
        orphan > 0 && orphan != leader && status & 0x7f == SIGKILL,
    );
    let child = spawn(|| {
        loop {
            // SAFETY: plain call.
            unsafe { pause() };
        }
    });
    // SAFETY: plain calls.
    check(
        "the parent moves a child to a group of its own",
        unsafe { setpgid(child, child) } == 0 && unsafe { getpgid(child) } == child,
    );
    // SAFETY: plain calls.
    unsafe { kill(-child, SIGKILL) };
    assert_eq!(wait_for(child), (0, SIGKILL));

    // A parent that ends first: the child sees the first process.
    let (r4, w4) = make_pipe();
    let middle = spawn(|| {
        spawn(|| {
            // SAFETY: plain calls.
            while unsafe { getppid() } != me {
                // SAFETY: plain call.
                unsafe { usleep(1000) };
            }
            put(w4, b"o");
            5
        });
        0
    });
    assert_eq!(wait_for(middle), (0, 0));
    get(r4, &mut byte);
    let mut status = 0;
    // SAFETY: plain calls.
    let orphan = unsafe { waitpid(-1, &mut status, 0) };
    check(
        "an orphan's parent is the first process",
        byte[0] == b'o' && orphan > 0 && status >> 8 == 5,
    );

    // With a thread running: the copy has the one that called fork.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let spinner = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) {
                n = n.wrapping_add(1);
                std::hint::spin_loop();
            }
            n
        })
    };
    let mut codes = Vec::new();
    for n in 0..8 {
        let child = spawn(move || 20 + n);
        codes.push(wait_for(child));
    }
    stop.store(true, Ordering::Relaxed);
    spinner.join().unwrap();
    check(
        "forks beside a running thread",
        codes == (0..8).map(|n| (20 + n, 0)).collect::<Vec<_>>(),
    );

    // Several at once, each with memory of its own.
    let children: Vec<i32> = (0..12)
        .map(|n| {
            spawn(move || {
                let mut own = vec![0u8; 2 << 20];
                for (i, b) in own.iter_mut().enumerate().step_by(4096) {
                    *b = (i / 4096 + n as usize) as u8;
                }
                let sum: usize = own.iter().step_by(4096).map(|b| *b as usize).sum();
                let expect: usize = (0..512).map(|i| (i + n as usize) & 0xff).sum();
                if sum == expect { n } else { 100 }
            })
        })
        .collect();
    let codes: Vec<(i32, i32)> = children.iter().map(|pid| wait_for(*pid)).collect();
    check(
        "a dozen at once, each with its own memory",
        codes == (0..12).map(|n| (n, 0)).collect::<Vec<_>>(),
    );

    // A signal read from a descriptor: blocked, so that no handler
    // takes it, and sent by a copy.
    let mut set = SigSet([0; 16]);
    set.0[0] = 1 << (SIGUSR1 - 1);
    // SAFETY: a complete set; SIG_BLOCK is 0.
    unsafe { sigprocmask(0, &set, std::ptr::null_mut()) };
    // SAFETY: as above.
    let sfd = unsafe { signalfd(-1, &set, 0) };
    let mut watch = PollFd {
        fd: sfd,
        events: 1,
        revents: 0,
    };
    // SAFETY: one entry.
    let quiet = unsafe { poll(&mut watch, 1, 0) };
    let child = spawn(|| {
        // The copy has the descriptor too, and nothing to read from it:
        // the signal it sends is the parent's.
        let mut own = PollFd {
            fd: sfd,
            events: 1,
            revents: 0,
        };
        // SAFETY: plain calls.
        unsafe { kill(getppid(), SIGUSR1) };
        // SAFETY: one entry.
        unsafe { poll(&mut own, 1, 50) }
    });
    // SAFETY: one entry; waits until the signal is there.
    let ready = unsafe { poll(&mut watch, 1, 10_000) };
    // SAFETY: zeroes are a valid record.
    let mut record: SignalRecord = unsafe { std::mem::zeroed() };
    // SAFETY: the record is 128 bytes.
    let got = unsafe { read(sfd, (&raw mut record).cast(), 128) };
    check(
        "a signalfd is ready when the signal comes, and reads who sent it",
        sfd >= 0
            && quiet == 0
            && ready == 1
            && got == 128
            && record.signo == SIGUSR1 as u32
            && record.pid == child as u32,
    );
    check(
        "and is not ready in a copy the signal was not for",
        wait_for(child) == (0, 0) && USR1.load(Ordering::SeqCst) == 0,
    );
    // SAFETY: this process's descriptor; SIG_UNBLOCK is 1.
    unsafe {
        close(sfd);
        sigprocmask(1, &set, std::ptr::null_mut());
    }

    // Who the application runs as, when the image says.
    // SAFETY: plain calls.
    let (uid, euid, gid) = unsafe { (getuid(), geteuid(), getgid()) };
    if uid != 0 {
        let child = spawn(|| {
            // SAFETY: plain calls.
            i32::from(unsafe { getuid() } != uid || unsafe { getgid() } != gid)
        });
        // SAFETY: plain calls.
        check(
            "it is not root, nor can it become root, and its copies are the same",
            euid == uid
                && wait_for(child) == (0, 0)
                && unsafe { setuid(0) } == -1
                && errno() == EPERM
                && unsafe { setgroups(0, std::ptr::null()) } == -1
                && unsafe { setuid(uid) } == 0,
        );
        if let Some(dir) = &dir {
            use std::os::unix::fs::MetadataExt;
            let made = std::fs::metadata(format!("{dir}/forks.shared")).unwrap();
            check(
                "the files it makes are its own",
                made.uid() == uid && made.gid() == gid,
            );
        }
    }

    // A parent that does not want to hear has nothing to wait for.
    set_action(SIGCHLD, SIG_IGN, 0);
    let child = spawn(|| 0);
    // SAFETY: plain calls.
    let got = unsafe { waitpid(child, std::ptr::null_mut(), 0) };
    check(
        "with SIGCHLD ignored children leave nothing behind",
        got == -1 && errno() == ECHILD,
    );
    set_action(SIGCHLD, SIG_DFL, 0);

    // The memory of a copy comes back when it ends.
    let warm = spawn(|| 0);
    wait_for(warm);
    let before = free_pages();
    for _ in 0..200 {
        let child = spawn(|| {
            let own = vec![7u8; 1 << 20];
            i32::from(own[4096] != 7)
        });
        assert_eq!(wait_for(child), (0, 0));
    }
    let after = free_pages();
    check(
        "two hundred copies later the memory is back",
        before.saturating_sub(after) < 64,
    );
    pidfds();
    scheduling_in_copies();
    println!("forks: ok");
}
