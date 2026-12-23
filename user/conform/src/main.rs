//! System call conformance: what each call returns at its edges, checked
//! against what Linux returns. Where the threads, signals and events
//! programs show that the calls work together, this one goes through them
//! one by one: wrong arguments, bad addresses, limits.
//!
//! Every check prints `ok:` or `FAIL:`; the program goes on after a
//! failure so that one run shows them all. The last line is
//! `conform: N checks, M failed` and the exit status is 0 only if M is 0.
//!
//! The C library is declared by hand: the test programs have no
//! dependencies.

use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicU32, Ordering};

const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const ESRCH: i32 = 3;
const EBADF: i32 = 9;
const EAGAIN: i32 = 11;
const ENOMEM: i32 = 12;
const EFAULT: i32 = 14;
const EEXIST: i32 = 17;
const EINVAL: i32 = 22;
const ENOTTY: i32 = 25;
const ESPIPE: i32 = 29;
const ENOSYS: i32 = 38;
const EOPNOTSUPP: i32 = 95;
const ETIMEDOUT: i32 = 110;

const PROT_NONE: i32 = 0;
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const RW: i32 = PROT_READ | PROT_WRITE;
const MAP_SHARED: i32 = 1;
const MAP_PRIVATE: i32 = 2;
const MAP_FIXED: i32 = 0x10;
const MAP_ANON: i32 = 0x20;
const MAP_FIXED_NOREPLACE: i32 = 0x100000;
const ANON: i32 = MAP_PRIVATE | MAP_ANON;
const MREMAP_MAYMOVE: i32 = 1;
const MADV_DONTNEED: i32 = 4;
const MADV_FREE: i32 = 8;
const PAGE: usize = 4096;
const FAILED: *mut c_void = usize::MAX as *mut c_void;

const O_WRONLY: i32 = 1;
const O_RDWR: i32 = 2;
const O_NONBLOCK: i32 = 0o4000;
const O_CLOEXEC: i32 = 0o2000000;
const F_DUPFD: i32 = 0;
const F_GETFD: i32 = 1;
const F_SETFD: i32 = 2;
const F_GETFL: i32 = 3;
const F_SETFL: i32 = 4;
const F_DUPFD_CLOEXEC: i32 = 1030;
const FD_CLOEXEC: i32 = 1;
const S_IFMT: u32 = 0o170000;
const S_IFIFO: u32 = 0o010000;
const S_IFCHR: u32 = 0o020000;

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const FUTEX: i64 = 202;
    pub const GETTID: i64 = 186;
    pub const SET_TID_ADDRESS: i64 = 218;
    pub const BRK: i64 = 12;
    pub const CLOCK_GETTIME: i64 = 228;
    pub const MPROTECT: i64 = 10;
    pub const SCHED_SETPARAM: i64 = 142;
    pub const SCHED_GETPARAM: i64 = 143;
    pub const SCHED_SETSCHEDULER: i64 = 144;
    pub const SCHED_GETSCHEDULER: i64 = 145;
    pub const SCHED_GET_PRIORITY_MAX: i64 = 146;
    pub const SCHED_GET_PRIORITY_MIN: i64 = 147;
    pub const GETPRIORITY: i64 = 140;
    pub const SETPRIORITY: i64 = 141;
    pub const SETXATTR: i64 = 188;
    pub const GETXATTR: i64 = 191;
    pub const FGETXATTR: i64 = 193;
    pub const LISTXATTR: i64 = 194;
}
#[cfg(target_arch = "aarch64")]
mod nr {
    pub const FUTEX: i64 = 98;
    pub const GETTID: i64 = 178;
    pub const SET_TID_ADDRESS: i64 = 96;
    pub const BRK: i64 = 214;
    pub const CLOCK_GETTIME: i64 = 113;
    pub const MPROTECT: i64 = 226;
    pub const SCHED_SETPARAM: i64 = 118;
    pub const SCHED_GETPARAM: i64 = 121;
    pub const SCHED_SETSCHEDULER: i64 = 119;
    pub const SCHED_GETSCHEDULER: i64 = 120;
    pub const SCHED_GET_PRIORITY_MAX: i64 = 125;
    pub const SCHED_GET_PRIORITY_MIN: i64 = 126;
    pub const GETPRIORITY: i64 = 141;
    pub const SETPRIORITY: i64 = 140;
    pub const SETXATTR: i64 = 5;
    pub const GETXATTR: i64 = 8;
    pub const FGETXATTR: i64 = 10;
    pub const LISTXATTR: i64 = 11;
}
const NR_CLOSE_RANGE: i64 = 436;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct TimeSpec {
    sec: i64,
    nsec: i64,
}

#[repr(C)]
struct IoVec {
    base: *mut c_void,
    len: usize,
}

#[repr(C)]
struct RLimit {
    cur: u64,
    max: u64,
}

#[repr(C)]
struct UtsName {
    sysname: [u8; 65],
    nodename: [u8; 65],
    release: [u8; 65],
    version: [u8; 65],
    machine: [u8; 65],
    domainname: [u8; 65],
}

#[repr(C)]
struct SigSet([u64; 16]);

#[repr(C)]
struct SigAction {
    handler: usize,
    mask: SigSet,
    flags: i32,
    restorer: usize,
}

unsafe extern "C" {
    fn syscall(nr: i64, ...) -> i64;
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64)
    -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
    fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
    fn mremap(addr: *mut c_void, old: usize, new: usize, flags: i32, ...) -> *mut c_void;
    fn madvise(addr: *mut c_void, len: usize, advice: i32) -> i32;
    fn pipe(fds: *mut i32) -> i32;
    fn pipe2(fds: *mut i32, flags: i32) -> i32;
    fn read(fd: i32, buf: *mut c_void, len: usize) -> isize;
    fn write(fd: i32, buf: *const c_void, len: usize) -> isize;
    fn readv(fd: i32, iov: *const IoVec, n: i32) -> isize;
    fn writev(fd: i32, iov: *const IoVec, n: i32) -> isize;
    fn close(fd: i32) -> i32;
    fn dup(fd: i32) -> i32;
    fn dup2(old: i32, new: i32) -> i32;
    fn dup3(old: i32, new: i32, flags: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn lseek(fd: i32, off: i64, whence: i32) -> i64;
    fn ioctl(fd: i32, req: u64, ...) -> i32;
    fn open(path: *const c_char, flags: i32, ...) -> i32;
    fn fstat(fd: i32, st: *mut [u64; 32]) -> i32;
    fn getcwd(buf: *mut u8, len: usize) -> *mut u8;
    fn umask(mask: u32) -> u32;
    fn clock_gettime(clock: i32, ts: *mut TimeSpec) -> i32;
    fn clock_getres(clock: i32, ts: *mut TimeSpec) -> i32;
    fn clock_nanosleep(clock: i32, flags: i32, req: *const TimeSpec, rem: *mut TimeSpec) -> i32;
    fn nanosleep(req: *const TimeSpec, rem: *mut TimeSpec) -> i32;
    fn gettimeofday(tv: *mut [i64; 2], tz: *mut c_void) -> i32;
    fn getpid() -> i32;
    fn getppid() -> i32;
    fn getuid() -> u32;
    fn geteuid() -> u32;
    fn getgid() -> u32;
    fn uname(u: *mut UtsName) -> i32;
    fn getrlimit(what: i32, lim: *mut RLimit) -> i32;
    fn sched_getaffinity(pid: i32, len: usize, mask: *mut u64) -> i32;
    fn getrandom(buf: *mut c_void, len: usize, flags: u32) -> isize;
    fn prctl(op: i32, ...) -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn sigaction(sig: i32, act: *const SigAction, old: *mut SigAction) -> i32;
    fn sigprocmask(how: i32, set: *const SigSet, old: *mut SigSet) -> i32;
    fn fork() -> i32;
    fn eventfd(initial: u32, flags: i32) -> i32;
    fn epoll_create(size: i32) -> i32;
    fn epoll_create1(flags: i32) -> i32;
    fn epoll_ctl(ep: i32, op: i32, fd: i32, event: *mut [u8; 16]) -> i32;
    fn epoll_wait(ep: i32, events: *mut [u8; 16], max: i32, timeout: i32) -> i32;
    fn timerfd_create(clock: i32, flags: i32) -> i32;
    fn timerfd_settime(
        fd: i32,
        flags: i32,
        new: *const [TimeSpec; 2],
        old: *mut [TimeSpec; 2],
    ) -> i32;
    fn poll(fds: *mut c_void, n: u64, timeout: i32) -> i32;
    fn getauxval(key: u64) -> u64;
    fn __errno_location() -> *mut i32;
}

fn errno() -> i32 {
    unsafe { *__errno_location() }
}

static CHECKS: AtomicU32 = AtomicU32::new(0);
static FAILURES: AtomicU32 = AtomicU32::new(0);

fn check(what: &str, ok: bool) {
    CHECKS.fetch_add(1, Ordering::Relaxed);
    if ok {
        println!("ok: {what}");
    } else {
        FAILURES.fetch_add(1, Ordering::Relaxed);
        println!("FAIL: {what} (errno {})", errno());
    }
}

/// Whether a call failed with exactly this error.
fn fails(result: i64, error: i32) -> bool {
    result == -1 && errno() == error
}

fn map(len: usize, prot: i32) -> *mut u8 {
    let p = unsafe { mmap(std::ptr::null_mut(), len, prot, ANON, -1, 0) };
    assert!(p != FAILED, "mmap: errno {}", errno());
    p.cast()
}

/// A pipe used to ask the kernel about memory: it reads and writes user
/// addresses and says EFAULT instead of faulting.
struct Probe(i32, i32);

impl Probe {
    fn new() -> Self {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
        Probe(fds[0], fds[1])
    }
    fn readable(&self, addr: *const u8) -> bool {
        let n = unsafe { write(self.1, addr.cast(), 1) };
        if n == 1 {
            let mut b = 0u8;
            unsafe { read(self.0, (&mut b as *mut u8).cast(), 1) };
        }
        n == 1
    }
    fn writable(&self, addr: *mut u8) -> bool {
        // Keep the byte that is there if the page turns out writable.
        let keep = if self.readable(addr) {
            unsafe { addr.read_volatile() }
        } else {
            0
        };
        unsafe { write(self.1, (&keep as *const u8).cast(), 1) };
        let ok = unsafe { read(self.0, addr.cast(), 1) == 1 };
        if !ok {
            // The byte is still in the pipe: take it out.
            let mut b = 0u8;
            unsafe { read(self.0, (&mut b as *mut u8).cast(), 1) };
        }
        ok
    }
}

fn memory(probe: &Probe) {
    let p = map(4 * PAGE, RW);
    check(
        "mmap: anonymous memory starts as zeros",
        unsafe { std::slice::from_raw_parts(p, 4 * PAGE) }
            .iter()
            .all(|&b| b == 0),
    );
    unsafe { p.add(PAGE).write_volatile(0x11) };
    check(
        "mmap: a length of zero is EINVAL",
        unsafe { mmap(std::ptr::null_mut(), 0, RW, ANON, -1, 0) } == FAILED && errno() == EINVAL,
    );
    check(
        "mmap: neither private nor shared is EINVAL",
        unsafe { mmap(std::ptr::null_mut(), PAGE, RW, MAP_ANON, -1, 0) } == FAILED
            && errno() == EINVAL,
    );
    check(
        "mmap: an offset that is not a page multiple is EINVAL",
        unsafe { mmap(std::ptr::null_mut(), PAGE, RW, ANON, -1, 1) } == FAILED && errno() == EINVAL,
    );
    check(
        "mmap: a file mapping of a bad descriptor is EBADF",
        unsafe { mmap(std::ptr::null_mut(), PAGE, RW, MAP_PRIVATE, -1, 0) } == FAILED
            && errno() == EBADF,
    );
    check(
        "mmap: a length beyond the address space is ENOMEM",
        unsafe { mmap(std::ptr::null_mut(), 1 << 60, RW, ANON, -1, 0) } == FAILED
            && errno() == ENOMEM,
    );
    let q = unsafe { mmap(p.cast(), PAGE, RW, ANON | MAP_FIXED_NOREPLACE, -1, 0) };
    check(
        "mmap: MAP_FIXED_NOREPLACE over a mapping is EEXIST",
        q == FAILED && errno() == EEXIST,
    );
    let q = unsafe { mmap(p.add(PAGE).cast(), PAGE, RW, ANON | MAP_FIXED, -1, 0) };
    check(
        "mmap: MAP_FIXED replaces what was there with zeros",
        q == unsafe { p.add(PAGE) }.cast() && unsafe { p.add(PAGE).read_volatile() } == 0,
    );
    check(
        "mmap: MAP_FIXED at an unaligned address is EINVAL",
        unsafe { mmap(p.add(1).cast(), PAGE, RW, ANON | MAP_FIXED, -1, 0) } == FAILED
            && errno() == EINVAL,
    );
    let shared = unsafe { mmap(std::ptr::null_mut(), PAGE, RW, MAP_SHARED | MAP_ANON, -1, 0) };
    check(
        "mmap: shared anonymous memory can be mapped",
        shared != FAILED,
    );

    check(
        "munmap: an unaligned address is EINVAL",
        fails(unsafe { munmap(p.add(1).cast(), PAGE) } as i64, EINVAL),
    );
    check(
        "munmap: a length of zero is EINVAL",
        fails(unsafe { munmap(p.cast(), 0) } as i64, EINVAL),
    );
    check(
        "munmap: a hole in the middle splits the mapping",
        unsafe { munmap(p.add(PAGE).cast(), PAGE) } == 0
            && probe.readable(p)
            && !probe.readable(unsafe { p.add(PAGE) })
            && probe.readable(unsafe { p.add(2 * PAGE) }),
    );
    check(
        "munmap: a range with nothing mapped succeeds",
        unsafe { munmap(p.add(PAGE).cast(), PAGE) } == 0,
    );

    check(
        "mprotect: read-only memory can be read, not written",
        unsafe { mprotect(p.cast(), PAGE, PROT_READ) } == 0
            && probe.readable(p)
            && !probe.writable(p),
    );
    check(
        "mprotect: no access means neither",
        unsafe { mprotect(p.cast(), PAGE, PROT_NONE) } == 0 && !probe.readable(p),
    );
    check(
        "mprotect: access comes back with the contents",
        unsafe { mprotect(p.cast(), PAGE, RW) } == 0 && probe.writable(p),
    );
    check(
        "mprotect: a range with a hole is ENOMEM",
        fails(unsafe { mprotect(p.cast(), 3 * PAGE, RW) } as i64, ENOMEM),
    );
    // The raw call: musl rounds the address before the kernel sees it.
    check(
        "mprotect: an unaligned address is EINVAL",
        fails(unsafe { syscall(nr::MPROTECT, p.add(1), PAGE, RW) }, EINVAL),
    );
    unsafe { munmap(p.cast(), 4 * PAGE) };

    // mremap.
    let p = map(2 * PAGE, RW);
    for i in 0..2 * PAGE {
        unsafe { p.add(i).write((i % 253) as u8) };
    }
    let q = unsafe { mremap(p.cast(), 2 * PAGE, 8 * PAGE, MREMAP_MAYMOVE) } as *mut u8;
    let kept =
        q.cast() != FAILED && (0..2 * PAGE).all(|i| unsafe { q.add(i).read() } == (i % 253) as u8);
    check(
        "mremap: growing keeps the contents and adds zeros",
        kept && unsafe { q.add(5 * PAGE).read() } == 0,
    );
    let r = unsafe { mremap(q.cast(), 8 * PAGE, PAGE, 0) } as *mut u8;
    check(
        "mremap: shrinking stays in place and frees the tail",
        r == q && !probe.readable(unsafe { q.add(PAGE) }),
    );
    // Something right behind it: growing in place is impossible.
    let wall = unsafe { mmap(q.add(PAGE).cast(), PAGE, RW, ANON | MAP_FIXED, -1, 0) };
    check(
        "mremap: no room and no permission to move is ENOMEM",
        wall != FAILED
            && unsafe { mremap(q.cast(), PAGE, 2 * PAGE, 0) } == FAILED
            && errno() == ENOMEM,
    );
    check(
        "mremap: an address that is not mapped is EFAULT",
        // A page that was mapped and no longer is: whatever else the
        // address space holds, nothing is there.
        unsafe {
            let gone = mmap(core::ptr::null_mut(), PAGE, RW, ANON, -1, 0);
            gone != FAILED
                && munmap(gone, PAGE) == 0
                && mremap(gone, PAGE, 2 * PAGE, MREMAP_MAYMOVE) == FAILED
        } && errno() == EFAULT,
    );
    unsafe { munmap(q.cast(), 2 * PAGE) };

    let p = map(2 * PAGE, RW);
    unsafe { p.write_volatile(9) };
    check(
        "madvise: MADV_DONTNEED gives the memory back as zeros",
        unsafe { madvise(p.cast(), 2 * PAGE, MADV_DONTNEED) } == 0
            && unsafe { p.read_volatile() } == 0,
    );
    // As a Linux before 4.5 and as the C kernel: Redis on ARM64 tests
    // for a bug of Linux by forking when MADV_FREE exists, and stops if
    // it cannot fork.
    unsafe { p.write_volatile(7) };
    check(
        "madvise: MADV_FREE is EINVAL, and the memory stays",
        fails(unsafe { madvise(p.cast(), PAGE, MADV_FREE) } as i64, EINVAL)
            && unsafe { p.read_volatile() } == 7,
    );
    check(
        "madvise: unknown advice is EINVAL",
        fails(unsafe { madvise(p.cast(), PAGE, 9999) } as i64, EINVAL),
    );
    unsafe { munmap(p.cast(), 2 * PAGE) };
    check(
        "madvise: memory that is not mapped is ENOMEM",
        fails(
            unsafe { madvise(p.cast(), PAGE, MADV_DONTNEED) } as i64,
            ENOMEM,
        ),
    );

    // The raw call: musl's sbrk refuses to move the break.
    let brk = |to: usize| unsafe { syscall(nr::BRK, to) } as usize;
    let top = brk(0);
    check(
        "brk: the heap grows where it ended",
        brk(top + 3 * PAGE) == top + 3 * PAGE && probe.writable((top + 2 * PAGE) as *mut u8),
    );
    check(
        "brk: and shrinks again",
        brk(top) == top && !probe.readable((top + 2 * PAGE) as *const u8),
    );
    check(
        "brk: an address it cannot reach leaves it where it was",
        brk(1 << 60) == top && brk(PAGE) == top,
    );
}

fn descriptors(probe: &Probe) {
    let (r, w) = (probe.0, probe.1);
    let a = unsafe { dup(r) };
    let b = unsafe { dup(r) };
    unsafe { close(a) };
    let c = unsafe { dup(r) };
    check(
        "dup: takes the lowest free descriptor",
        a > 2 && b == a + 1 && c == a,
    );
    check(
        "dup: a bad descriptor is EBADF",
        fails(unsafe { dup(999) } as i64, EBADF),
    );
    check("dup2: onto itself returns it", unsafe { dup2(r, r) } == r);
    check(
        "dup2: from a bad descriptor is EBADF",
        fails(unsafe { dup2(999, c) } as i64, EBADF),
    );
    check(
        "dup2: replaces an open descriptor",
        unsafe { dup2(w, c) } == c && unsafe { write(c, b"x".as_ptr().cast(), 1) } == 1,
    );
    let mut byte = 0u8;
    unsafe { read(r, (&mut byte as *mut u8).cast(), 1) };
    check(
        "dup3: onto itself is EINVAL",
        fails(unsafe { dup3(r, r, 0) } as i64, EINVAL),
    );
    check(
        "dup3: unknown flags are EINVAL",
        fails(unsafe { dup3(r, c, 1) } as i64, EINVAL),
    );
    check(
        "dup3: O_CLOEXEC marks the copy only",
        unsafe { dup3(r, c, O_CLOEXEC) } == c
            && unsafe { fcntl(c, F_GETFD) } == FD_CLOEXEC
            && unsafe { fcntl(r, F_GETFD) } == 0,
    );
    check(
        "fcntl: F_SETFD clears the mark",
        unsafe { fcntl(c, F_SETFD, 0) } == 0 && unsafe { fcntl(c, F_GETFD) } == 0,
    );
    let d = unsafe { fcntl(r, F_DUPFD, 100) };
    let e = unsafe { fcntl(r, F_DUPFD_CLOEXEC, 100) };
    check(
        "fcntl: F_DUPFD starts at the number given",
        d == 100 && e == 101 && unsafe { fcntl(e, F_GETFD) } == FD_CLOEXEC,
    );
    check(
        "fcntl: F_GETFL reports the access mode",
        unsafe { fcntl(r, F_GETFL) } & 3 == 0 && unsafe { fcntl(w, F_GETFL) } & 3 == O_WRONLY,
    );
    unsafe { fcntl(d, F_SETFL, O_NONBLOCK) };
    check(
        "fcntl: status flags are shared by duplicates",
        unsafe { fcntl(r, F_GETFL) } & O_NONBLOCK != 0
            && fails(
                unsafe { read(r, (&mut byte as *mut u8).cast(), 1) } as i64,
                EAGAIN,
            ),
    );
    unsafe { fcntl(d, F_SETFL, 0) };
    check(
        "fcntl: an unknown command is EINVAL",
        fails(unsafe { fcntl(r, 9999) } as i64, EINVAL),
    );
    check(
        "fcntl: a bad descriptor is EBADF",
        fails(unsafe { fcntl(999, F_GETFD) } as i64, EBADF),
    );
    check(
        "close_range: closes every descriptor in the range",
        unsafe { syscall(NR_CLOSE_RANGE, 100u32, 101u32, 0u32) } == 0
            && fails(unsafe { fcntl(d, F_GETFD) } as i64, EBADF)
            && fails(unsafe { fcntl(e, F_GETFD) } as i64, EBADF),
    );
    check(
        "close_range: first above last is EINVAL",
        fails(unsafe { syscall(NR_CLOSE_RANGE, 5u32, 4u32, 0u32) }, EINVAL),
    );
    check(
        "close: twice is EBADF",
        unsafe { close(b) } == 0 && fails(unsafe { close(b) } as i64, EBADF),
    );
    unsafe { close(c) };

    check(
        "read: from the writing end is EBADF",
        fails(
            unsafe { read(w, (&mut byte as *mut u8).cast(), 1) } as i64,
            EBADF,
        ),
    );
    check(
        "write: to the reading end is EBADF",
        fails(unsafe { write(r, b"x".as_ptr().cast(), 1) } as i64, EBADF),
    );
    check(
        "write: nothing is written from a bad address",
        fails(unsafe { write(w, 8 as *const c_void, 1) } as i64, EFAULT),
    );
    check(
        "write: a length of zero writes nothing",
        unsafe { write(w, b"".as_ptr().cast(), 0) } == 0,
    );
    unsafe { write(w, b"abcdef".as_ptr().cast(), 6) };
    check(
        "read: into a bad address is EFAULT",
        fails(unsafe { read(r, 8 as *mut c_void, 6) } as i64, EFAULT),
    );
    let (mut x, mut y) = ([0u8; 2], [0u8; 8]);
    let iov = [
        IoVec {
            base: x.as_mut_ptr().cast(),
            len: 2,
        },
        IoVec {
            base: y.as_mut_ptr().cast(),
            len: 8,
        },
    ];
    // The failed read must have left the bytes in the pipe. Without
    // blocking, so that a kernel that lost them fails instead of hanging.
    unsafe { fcntl(r, F_SETFL, O_NONBLOCK) };
    let n = unsafe { readv(r, iov.as_ptr(), 2) };
    unsafe { fcntl(r, F_SETFL, 0) };
    check("read: a failed read leaves the data in the pipe", n == 6);
    check(
        "readv: fills the buffers in order",
        &x == b"ab" && &y[..4] == b"cdef",
    );
    let out = [
        IoVec {
            base: x.as_mut_ptr().cast(),
            len: 2,
        },
        IoVec {
            base: std::ptr::null_mut(),
            len: 0,
        },
        IoVec {
            base: y.as_mut_ptr().cast(),
            len: 4,
        },
    ];
    let mut back = [0u8; 8];
    check(
        "writev: gathers the buffers",
        unsafe { writev(w, out.as_ptr(), 3) } == 6
            && unsafe { read(r, back.as_mut_ptr().cast(), 8) } == 6
            && &back[..6] == b"abcdef",
    );
    check(
        "writev: more than 1024 buffers is EINVAL",
        fails(unsafe { writev(w, out.as_ptr(), 1025) } as i64, EINVAL),
    );
    check(
        "writev: a negative count is EINVAL",
        fails(unsafe { writev(w, out.as_ptr(), -1) } as i64, EINVAL),
    );
    check(
        "lseek: a pipe has no position",
        fails(unsafe { lseek(r, 0, 0) }, ESPIPE),
    );
    check(
        "ioctl: a pipe is not a terminal",
        fails(
            unsafe { ioctl(r, 0x5413, back.as_mut_ptr()) } as i64,
            ENOTTY,
        ),
    );
    let mut st = [0u64; 32];
    // st_mode is the 32-bit word at byte 24 on x86_64 and at byte 16 on ARM64.
    let mode = |st: &[u64; 32]| {
        if cfg!(target_arch = "x86_64") {
            st[3] as u32
        } else {
            st[2] as u32
        }
    };
    check(
        "fstat: a pipe is a FIFO",
        unsafe { fstat(r, &mut st) } == 0 && mode(&st) & S_IFMT == S_IFIFO,
    );
    check(
        "fstat: standard output is a character device",
        unsafe { fstat(1, &mut st) } == 0 && mode(&st) & S_IFMT == S_IFCHR,
    );
    check(
        "fstat: a bad descriptor is EBADF",
        fails(unsafe { fstat(999, &mut st) } as i64, EBADF),
    );
    let mut fds = [0i32; 2];
    check(
        "pipe2: unknown flags are EINVAL",
        fails(unsafe { pipe2(fds.as_mut_ptr(), 1) } as i64, EINVAL),
    );
    check(
        "pipe2: a bad address is EFAULT",
        fails(unsafe { pipe2(8 as *mut i32, 0) } as i64, EFAULT),
    );

    let null = unsafe { open(c"/dev/null".as_ptr(), O_RDWR) };
    check(
        "/dev/null: swallows writes and reads as empty",
        null >= 0
            && unsafe { write(null, b"abc".as_ptr().cast(), 3) } == 3
            && unsafe { read(null, back.as_mut_ptr().cast(), 8) } == 0,
    );
    let zero = unsafe { open(c"/dev/zero".as_ptr(), 0) };
    back = [7; 8];
    check(
        "/dev/zero: reads as zeros",
        zero >= 0 && unsafe { read(zero, back.as_mut_ptr().cast(), 8) } == 8 && back == [0; 8],
    );
    let random = unsafe { open(c"/dev/urandom".as_ptr(), 0) };
    let mut big = [0u8; 64];
    check(
        "/dev/urandom: reads as something else",
        random >= 0
            && unsafe { read(random, big.as_mut_ptr().cast(), 64) } == 64
            && big.iter().any(|&b| b != 0),
    );
    check(
        "open: a file that does not exist is ENOENT",
        fails(unsafe { open(c"/no/such/file".as_ptr(), 0) } as i64, ENOENT),
    );
    check(
        "open: a bad path address is EFAULT",
        fails(unsafe { open(8 as *const c_char, 0) } as i64, EFAULT),
    );
    unsafe {
        close(null);
        close(zero);
        close(random);
    }
    let mut cwd = [0u8; 64];
    check(
        "getcwd: a directory that starts at the root",
        !unsafe { getcwd(cwd.as_mut_ptr(), 64) }.is_null() && cwd[0] == b'/',
    );
    let old = unsafe { umask(0o027) };
    check(
        "umask: returns the mask it replaces",
        unsafe { umask(old) } == 0o027,
    );
}

fn now(clock: i32) -> Option<u64> {
    let mut ts = TimeSpec::default();
    (unsafe { clock_gettime(clock, &mut ts) } == 0)
        .then_some(ts.sec as u64 * 1_000_000_000 + ts.nsec as u64)
}

fn time() {
    let a = now(1).unwrap_or(0);
    let mut last = a;
    let mut monotonic = true;
    for _ in 0..10_000 {
        let t = now(1).unwrap_or(0);
        monotonic &= t >= last;
        last = t;
    }
    check(
        "clock_gettime: the monotonic clock never goes back",
        monotonic && last > a,
    );
    // 2024-01-01: a wall clock that works is later than that.
    check(
        "clock_gettime: the wall clock knows the date",
        now(0).is_some_and(|t| t / 1_000_000_000 > 1_704_067_200),
    );
    let mut tv = [0i64; 2];
    let wall = now(0).unwrap_or(0) / 1_000_000_000;
    check(
        "gettimeofday: agrees with the wall clock",
        unsafe { gettimeofday(&mut tv, std::ptr::null_mut()) } == 0
            && (tv[0] as u64).abs_diff(wall) <= 1,
    );
    check(
        "clock_gettime: the boot clock runs",
        now(7).is_some_and(|t| t > 0),
    );
    check(
        "clock_gettime: an unknown clock is EINVAL",
        fails(
            unsafe { clock_gettime(999, &mut TimeSpec::default()) } as i64,
            EINVAL,
        ),
    );
    let mut res = TimeSpec::default();
    check(
        "clock_getres: nanosecond resolution",
        unsafe { clock_getres(1, &mut res) } == 0 && res.sec == 0 && res.nsec == 1,
    );
    // Dynamic per-thread and per-process CPU clocks (pthread_getcpuclockid / clock_getcpuclockid).
    let pid = unsafe { getpid() };
    let tid_clk = ((!pid) << 3) | 4 | 2;
    let pid_clk = ((!pid) << 3) | 2;
    let self_tid_clk = (!0i32 << 3) | 4 | 2;
    let missing_tid_clk = ((!999_999i32) << 3) | 4 | 2;
    check(
        "clock_gettime: dynamic per-thread and per-process CPU clocks work",
        now(tid_clk).is_some()
            && now(pid_clk).is_some()
            && now(self_tid_clk).is_some()
            && unsafe { clock_getres(tid_clk, &mut res) } == 0
            && res.nsec == 1,
    );
    check(
        "clock_gettime: invalid or missing dynamic CPU clock is EINVAL",
        fails(
            unsafe { clock_gettime(-1, &mut TimeSpec::default()) } as i64,
            EINVAL,
        ) && fails(
            unsafe { clock_gettime(missing_tid_clk, &mut TimeSpec::default()) } as i64,
            EINVAL,
        ),
    );
    check(
        "sysfs/procfs: CPU topology and meminfo files are readable",
        std::fs::read_to_string("/sys/devices/system/cpu/possible")
            .is_ok_and(|s| s.starts_with('0'))
            && std::fs::read_to_string("/proc/cpuinfo").is_ok_and(|s| s.contains("processor\t: 0"))
            && std::fs::read_to_string("/proc/meminfo").is_ok_and(|s| s.contains("MemTotal:"))
            && std::fs::read_to_string("/proc/stat").is_ok_and(|s| s.contains("cpu0 ")),
    );
    let (p0, t0) = (now(2).unwrap_or(0), now(3).unwrap_or(0));
    let started = now(1).unwrap_or(0);
    while now(1).unwrap_or(u64::MAX) < started + 20_000_000 {
        std::hint::spin_loop();
    }
    let (p1, t1) = (now(2).unwrap_or(0), now(3).unwrap_or(0));
    check(
        "clock_gettime: CPU time advances while the thread computes",
        p1 - p0 >= 15_000_000 && t1 - t0 >= 15_000_000 && t1 - t0 <= 40_000_000,
    );
    // Read again, after the line above is written: on a host where each
    // byte of the console is slow to give (nested virtualization, 5 ms for
    // that line), writing it is time on the CPU and none of the sleep's.
    let t1 = now(3).unwrap_or(0);
    let started = now(1).unwrap_or(0);
    unsafe {
        nanosleep(
            &TimeSpec {
                sec: 0,
                nsec: 20_000_000,
            },
            std::ptr::null_mut(),
        )
    };
    let slept = now(1).unwrap_or(0) - started;
    let t2 = now(3).unwrap_or(0);
    check(
        "nanosleep: sleeps at least as long as asked",
        (20_000_000..500_000_000).contains(&slept),
    );
    check(
        "clock_gettime: CPU time stands still while it sleeps",
        t2 - t1 < 5_000_000,
    );
    check(
        "nanosleep: a billion nanoseconds is EINVAL",
        fails(
            unsafe {
                nanosleep(
                    &TimeSpec {
                        sec: 0,
                        nsec: 1_000_000_000,
                    },
                    std::ptr::null_mut(),
                )
            } as i64,
            EINVAL,
        ),
    );
    check(
        "nanosleep: a negative time is EINVAL",
        fails(
            unsafe { nanosleep(&TimeSpec { sec: -1, nsec: 0 }, std::ptr::null_mut()) } as i64,
            EINVAL,
        ),
    );
    // clock_nanosleep returns the error instead of setting errno.
    let past = TimeSpec { sec: 0, nsec: 1 };
    let started = now(1).unwrap_or(0);
    check(
        "clock_nanosleep: an absolute time in the past returns at once",
        unsafe { clock_nanosleep(1, 1, &past, std::ptr::null_mut()) } == 0
            && now(1).unwrap_or(0) - started < 10_000_000,
    );
    let target = now(1).unwrap_or(0) + 20_000_000;
    let abs = TimeSpec {
        sec: (target / 1_000_000_000) as i64,
        nsec: (target % 1_000_000_000) as i64,
    };
    check(
        "clock_nanosleep: an absolute time is waited for",
        unsafe { clock_nanosleep(1, 1, &abs, std::ptr::null_mut()) } == 0
            && now(1).unwrap_or(0) >= target,
    );
    check(
        "clock_nanosleep: an unknown clock is EINVAL",
        unsafe { clock_nanosleep(999, 0, &past, std::ptr::null_mut()) } == EINVAL,
    );
}

/// Policies, priorities and nice values: kept and told back, as a
/// program that sets them reads them.
fn scheduling() {
    const SCHED_OTHER: i64 = 0;
    const SCHED_FIFO: i64 = 1;
    const SCHED_RESET_ON_FORK: i64 = 0x4000_0000;
    let call = |nr: i64, a: i64, b: i64, c: i64| unsafe { syscall(nr, a, b, c) };
    check(
        "sched_get_priority_max/min: 1 to 99 for FIFO, 0 for the normal policy",
        call(nr::SCHED_GET_PRIORITY_MAX, SCHED_FIFO, 0, 0) == 99
            && call(nr::SCHED_GET_PRIORITY_MIN, SCHED_FIFO, 0, 0) == 1
            && call(nr::SCHED_GET_PRIORITY_MAX, SCHED_OTHER, 0, 0) == 0,
    );
    check(
        "sched_get_priority_max: an unknown policy is EINVAL",
        fails(call(nr::SCHED_GET_PRIORITY_MAX, 4, 0, 0), EINVAL),
    );
    check(
        "sched_getscheduler: the normal policy to begin with",
        call(nr::SCHED_GETSCHEDULER, 0, 0, 0) == SCHED_OTHER,
    );
    // The priority the calls read and write, only through this pointer.
    let cell = Box::into_raw(Box::new(10i32));
    let at = cell as i64;
    let set = |v: i32| unsafe { cell.write(v) };
    let get = || unsafe { cell.read() };
    check(
        "sched_setscheduler: FIFO at 10 is kept and told back",
        call(
            nr::SCHED_SETSCHEDULER,
            0,
            SCHED_FIFO | SCHED_RESET_ON_FORK,
            at,
        ) == 0
            && call(nr::SCHED_GETSCHEDULER, 0, 0, 0) == SCHED_FIFO | SCHED_RESET_ON_FORK
            && {
                set(0);
                call(nr::SCHED_GETPARAM, 0, at, 0) == 0 && get() == 10
            },
    );
    set(0);
    check(
        "sched_setparam: a priority FIFO does not take is EINVAL",
        fails(call(nr::SCHED_SETPARAM, 0, at, 0), EINVAL),
    );
    set(5);
    check(
        "sched_setscheduler: the normal policy takes only 0",
        fails(call(nr::SCHED_SETSCHEDULER, 0, SCHED_OTHER, at), EINVAL),
    );
    set(0);
    check(
        "sched_setscheduler: back to the normal policy; no such process is ESRCH",
        call(nr::SCHED_SETSCHEDULER, 0, SCHED_OTHER, at) == 0
            && call(nr::SCHED_GETSCHEDULER, 0, 0, 0) == SCHED_OTHER
            && fails(call(nr::SCHED_GETSCHEDULER, 99999, 0, 0), ESRCH)
            && fails(call(nr::SCHED_GETPARAM, 0, 0, 0), EINVAL),
    );
    drop(unsafe { Box::from_raw(cell) });
    // The system call says 20 minus the nice value.
    check(
        "getpriority: nice 0 to begin with",
        call(nr::GETPRIORITY, 0, 0, 0) == 20,
    );
    check(
        "setpriority: nice 10 is kept; past 19 is 19",
        call(nr::SETPRIORITY, 0, 0, 10) == 0
            && call(nr::GETPRIORITY, 0, 0, 0) == 10
            && call(nr::SETPRIORITY, 0, 0, 40) == 0
            && call(nr::GETPRIORITY, 0, 0, 0) == 1
            && call(nr::SETPRIORITY, 0, 0, 0) == 0,
    );
    check(
        "getpriority: an unknown kind is EINVAL",
        fails(call(nr::GETPRIORITY, 7, 0, 0), EINVAL),
    );
    // Extended attributes: none is kept anywhere.
    let name = c"user.test".as_ptr() as i64;
    let mut value = [0u8; 16];
    let buf = value.as_mut_ptr() as i64;
    check(
        "getxattr: a file has no extended attributes (EOPNOTSUPP)",
        fails(
            unsafe { syscall(nr::GETXATTR, c"/".as_ptr(), name, buf, 16i64) },
            EOPNOTSUPP,
        ),
    );
    check(
        "setxattr: none can be set (EOPNOTSUPP)",
        fails(
            unsafe { syscall(nr::SETXATTR, c"/".as_ptr(), name, buf, 1i64, 0i64) },
            EOPNOTSUPP,
        ),
    );
    check(
        "listxattr: the list is empty",
        unsafe { syscall(nr::LISTXATTR, c"/".as_ptr(), buf, 16i64) } == 0,
    );
    check(
        "getxattr: a file that is not there is ENOENT; a closed descriptor EBADF",
        fails(
            unsafe { syscall(nr::GETXATTR, c"/no/such/file".as_ptr(), name, buf, 16i64) },
            ENOENT,
        ) && fails(
            unsafe { syscall(nr::FGETXATTR, 999i64, name, buf, 16i64) },
            EBADF,
        ),
    );
}

fn process() {
    let pid = unsafe { getpid() };
    let tid = unsafe { syscall(nr::GETTID) };
    check(
        "getpid: the main thread's id is the process's",
        pid > 0 && tid == pid as i64,
    );
    check(
        "getppid: there is no parent to speak of",
        unsafe { getppid() } >= 0,
    );
    check(
        "getuid: the application is root in its VM",
        unsafe { getuid() } == 0 && unsafe { geteuid() } == 0 && unsafe { getgid() } == 0,
    );
    let mut u: UtsName = unsafe { std::mem::zeroed() };
    let machine = if cfg!(target_arch = "x86_64") {
        &b"x86_64\0"[..]
    } else {
        &b"aarch64\0"[..]
    };
    check(
        "uname: says Linux and the architecture",
        unsafe { uname(&mut u) } == 0
            && u.sysname.starts_with(b"Linux\0")
            && u.machine.starts_with(machine),
    );
    // glibc refuses to start on a kernel older than the one it was built for.
    let release: Vec<u32> = u
        .release
        .split(|&b| !b.is_ascii_digit())
        .take(2)
        .filter_map(|s| std::str::from_utf8(s).ok()?.parse().ok())
        .collect();
    check(
        "uname: a release recent enough for today's C libraries",
        release.len() == 2 && (release[0], release[1]) >= (5, 10),
    );
    check(
        "uname: a bad address is EFAULT",
        fails(
            unsafe {
                syscall(
                    if cfg!(target_arch = "x86_64") {
                        63
                    } else {
                        160
                    },
                    8usize,
                )
            },
            EFAULT,
        ),
    );
    let mut lim = RLimit { cur: 0, max: 0 };
    check(
        "getrlimit: the stack has a limit",
        unsafe { getrlimit(3, &mut lim) } == 0 && lim.cur >= 1 << 20,
    );
    check(
        "getrlimit: descriptors have a limit",
        unsafe { getrlimit(7, &mut lim) } == 0 && lim.cur >= 1024,
    );
    check(
        "getrlimit: an unknown resource is EINVAL",
        fails(unsafe { getrlimit(999, &mut lim) } as i64, EINVAL),
    );
    let mut mask = [0u64; 16];
    let cpus = std::thread::available_parallelism().map_or(0, |n| n.get() as u32);
    check(
        "sched_getaffinity: one bit per CPU",
        unsafe { sched_getaffinity(0, 128, mask.as_mut_ptr()) } == 0
            && mask.iter().map(|m| m.count_ones()).sum::<u32>() == cpus,
    );
    scheduling();
    let mut name = [0u8; 16];
    check(
        "prctl: a thread name is kept",
        unsafe { prctl(15, c"conformance".as_ptr()) } == 0
            && unsafe { prctl(16, name.as_mut_ptr()) } == 0
            && name.starts_with(b"conformance\0"),
    );
    check(
        "prctl: an unknown operation is EINVAL",
        fails(
            unsafe { prctl(9999, 0usize, 0usize, 0usize, 0usize) } as i64,
            EINVAL,
        ),
    );

    let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
    let got = unsafe { getrandom(a.as_mut_ptr().cast(), 32, 0) } == 32
        && unsafe { getrandom(b.as_mut_ptr().cast(), 32, 0) } == 32;
    check("getrandom: two draws differ", got && a != b && a != [0; 32]);
    check(
        "getrandom: unknown flags are EINVAL",
        fails(
            unsafe { getrandom(a.as_mut_ptr().cast(), 32, 0x80) } as i64,
            EINVAL,
        ),
    );
    check(
        "getrandom: a bad address is EFAULT",
        fails(unsafe { getrandom(8 as *mut c_void, 32, 0) } as i64, EFAULT),
    );
    check(
        "getrandom: a length of zero returns zero",
        unsafe { getrandom(a.as_mut_ptr().cast(), 0, 0) } == 0,
    );

    check(
        "a system call that does not exist is ENOSYS",
        fails(unsafe { syscall(1023) }, ENOSYS),
    );
    // One application per VM: a new process needs a capability the
    // manifest does not grant by default.
    let child = unsafe { fork() };
    if child == 0 {
        std::process::exit(0);
    }
    check(
        "fork: refused without the capability",
        fails(child as i64, ENOSYS),
    );
}

fn signals_and_futexes() {
    let pid = unsafe { getpid() };
    check(
        "kill: signal 0 only checks that the process exists",
        unsafe { kill(pid, 0) } == 0,
    );
    check(
        "kill: a process that does not exist is ESRCH",
        fails(unsafe { kill(pid + 1000, 0) } as i64, ESRCH),
    );
    check(
        "kill: a signal number out of range is EINVAL",
        fails(unsafe { kill(pid, 65) } as i64, EINVAL),
    );
    let act = SigAction {
        handler: 1,
        mask: SigSet([0; 16]),
        flags: 0,
        restorer: 0,
    };
    check(
        "sigaction: SIGKILL cannot be caught",
        fails(
            unsafe { sigaction(9, &act, std::ptr::null_mut()) } as i64,
            EINVAL,
        ),
    );
    check(
        "sigaction: SIGSTOP cannot be caught",
        fails(
            unsafe { sigaction(19, &act, std::ptr::null_mut()) } as i64,
            EINVAL,
        ),
    );
    check(
        "sigaction: signal 0 is EINVAL",
        fails(
            unsafe { sigaction(0, &act, std::ptr::null_mut()) } as i64,
            EINVAL,
        ),
    );
    let mut old: SigAction = unsafe { std::mem::zeroed() };
    check(
        "sigaction: the previous action can be read",
        unsafe { sigaction(10, std::ptr::null(), &mut old) } == 0 && old.handler == 0,
    );
    let all = SigSet([u64::MAX; 16]);
    let mut cur = SigSet([0; 16]);
    unsafe { sigprocmask(2, &all, std::ptr::null_mut()) };
    unsafe { sigprocmask(2, &SigSet([0; 16]), &mut cur) };
    let (kill_bit, stop_bit) = (1u64 << 8, 1u64 << 18);
    check(
        "sigprocmask: SIGKILL and SIGSTOP cannot be blocked",
        cur.0[0] & (kill_bit | stop_bit) == 0 && cur.0[0] & 1 == 1,
    );

    let word = AtomicU32::new(5);
    let addr = word.as_ptr();
    let short = TimeSpec {
        sec: 0,
        nsec: 10_000_000,
    };
    check(
        "futex: a word that changed is EAGAIN",
        fails(unsafe { syscall(nr::FUTEX, addr, 0, 4u32, 0usize) }, EAGAIN),
    );
    check(
        "futex: a wait with a timeout ends with ETIMEDOUT",
        fails(
            unsafe { syscall(nr::FUTEX, addr, 0, 5u32, &short) },
            ETIMEDOUT,
        ),
    );
    check(
        "futex: waking nobody returns zero",
        unsafe { syscall(nr::FUTEX, addr, 1, 10) } == 0,
    );
    check(
        "futex: an unaligned address is EINVAL",
        fails(
            unsafe { syscall(nr::FUTEX, addr as usize + 1, 0, 5u32, &short) },
            EINVAL,
        ),
    );
    check(
        "futex: a bad address is EFAULT",
        fails(
            unsafe { syscall(nr::FUTEX, 4096usize, 0, 5u32, &short) },
            EFAULT,
        ),
    );
    check(
        "futex: an unknown operation is ENOSYS",
        fails(unsafe { syscall(nr::FUTEX, addr, 99, 0) }, ENOSYS),
    );
    let tid = unsafe { syscall(nr::GETTID) };
    check(
        "set_tid_address: returns the thread's id",
        unsafe { syscall(nr::SET_TID_ADDRESS, 0usize) } == tid,
    );
}

fn events() {
    check(
        "eventfd: unknown flags are EINVAL",
        fails(unsafe { eventfd(0, 0x10) } as i64, EINVAL),
    );
    let ev = unsafe { eventfd(0, O_NONBLOCK) };
    check(
        "eventfd: a write of fewer than 8 bytes is EINVAL",
        fails(
            unsafe { write(ev, b"abcd".as_ptr().cast(), 4) } as i64,
            EINVAL,
        ),
    );
    check(
        "eventfd: the largest value cannot be written",
        fails(
            unsafe { write(ev, u64::MAX.to_ne_bytes().as_ptr().cast(), 8) } as i64,
            EINVAL,
        ),
    );
    check(
        "eventfd: a counter that would overflow is EAGAIN",
        unsafe { write(ev, (u64::MAX - 1).to_ne_bytes().as_ptr().cast(), 8) } == 8
            && fails(
                unsafe { write(ev, 1u64.to_ne_bytes().as_ptr().cast(), 8) } as i64,
                EAGAIN,
            ),
    );

    check(
        "epoll_create: a size of zero is EINVAL",
        fails(unsafe { epoll_create(0) } as i64, EINVAL),
    );
    check(
        "epoll_create1: unknown flags are EINVAL",
        fails(unsafe { epoll_create1(1) } as i64, EINVAL),
    );
    let ep = unsafe { epoll_create1(O_CLOEXEC) };
    let mut event = [0u8; 16];
    event[0] = 1;
    check(
        "epoll_create1: O_CLOEXEC is honoured",
        ep >= 0 && unsafe { fcntl(ep, F_GETFD) } == FD_CLOEXEC,
    );
    check(
        "epoll_ctl: an instance cannot watch itself",
        fails(unsafe { epoll_ctl(ep, 1, ep, &mut event) } as i64, EINVAL),
    );
    check(
        "epoll_ctl: a bad descriptor is EBADF",
        fails(unsafe { epoll_ctl(ep, 1, 999, &mut event) } as i64, EBADF),
    );
    check(
        "epoll_ctl: on something that is not an epoll is EINVAL",
        fails(unsafe { epoll_ctl(ev, 1, ep, &mut event) } as i64, EINVAL),
    );
    check(
        "epoll_ctl: a file that cannot be polled is EPERM whatever else is wrong",
        {
            let null = unsafe { open(c"/dev/null".as_ptr(), 0) };
            let r = fails(unsafe { epoll_ctl(ev, 1, null, &mut event) } as i64, EPERM)
                && fails(unsafe { epoll_ctl(ep, 2, null, &mut event) } as i64, EPERM);
            unsafe { close(null) };
            r
        },
    );
    check(
        "epoll_ctl: an unknown operation is EINVAL",
        fails(unsafe { epoll_ctl(ep, 9, ev, &mut event) } as i64, EINVAL),
    );
    check("epoll_ctl: /dev/null cannot be polled", {
        let null = unsafe { open(c"/dev/null".as_ptr(), 0) };
        let r = fails(unsafe { epoll_ctl(ep, 1, null, &mut event) } as i64, EPERM);
        unsafe { close(null) };
        r
    });
    check(
        "epoll_wait: room for no events is EINVAL",
        fails(unsafe { epoll_wait(ep, &mut event, 0, 0) } as i64, EINVAL),
    );
    check(
        "epoll_wait: a bad descriptor is EBADF",
        fails(unsafe { epoll_wait(999, &mut event, 1, 0) } as i64, EBADF),
    );
    check(
        "epoll_wait: on something that is not an epoll is EINVAL",
        fails(unsafe { epoll_wait(ev, &mut event, 1, 0) } as i64, EINVAL),
    );
    let outer = unsafe { epoll_create1(0) };
    check(
        "epoll_ctl: one instance can watch another",
        unsafe { epoll_ctl(outer, 1, ep, &mut event) } == 0,
    );
    unsafe { epoll_ctl(ep, 1, ev, &mut event) };
    let mut got = [0u8; 16];
    check(
        "epoll_wait: readiness passes through a nested instance",
        unsafe { epoll_wait(outer, &mut got, 1, 0) } == 1,
    );

    check(
        "timerfd_create: an unknown clock is EINVAL",
        fails(unsafe { timerfd_create(999, 0) } as i64, EINVAL),
    );
    check(
        "timerfd_create: unknown flags are EINVAL",
        fails(unsafe { timerfd_create(1, 1) } as i64, EINVAL),
    );
    let tf = unsafe { timerfd_create(1, O_NONBLOCK) };
    let bad = [
        TimeSpec::default(),
        TimeSpec {
            sec: 0,
            nsec: 1_000_000_000,
        },
    ];
    check(
        "timerfd_settime: a billion nanoseconds is EINVAL",
        fails(
            unsafe { timerfd_settime(tf, 0, &bad, std::ptr::null_mut()) } as i64,
            EINVAL,
        ),
    );
    check(
        "timerfd_settime: on another kind of descriptor is EINVAL",
        fails(
            unsafe { timerfd_settime(ev, 0, &bad, std::ptr::null_mut()) } as i64,
            EINVAL,
        ),
    );
    let mut buf = [0u8; 8];
    check(
        "timerfd: an unarmed timer has nothing to read",
        fails(
            unsafe { read(tf, buf.as_mut_ptr().cast(), 8) } as i64,
            EAGAIN,
        ),
    );
    check(
        "timerfd: a read of fewer than 8 bytes is EINVAL",
        fails(
            unsafe { read(tf, buf.as_mut_ptr().cast(), 4) } as i64,
            EINVAL,
        ),
    );
    check(
        "poll: a bad address is EFAULT",
        fails(unsafe { poll(8 as *mut c_void, 1, 0) } as i64, EFAULT),
    );
    check(
        "poll: more descriptors than the limit is EINVAL",
        fails(
            unsafe { poll(buf.as_mut_ptr().cast(), 1 << 30, 0) } as i64,
            EINVAL,
        ),
    );
    unsafe {
        close(tf);
        close(outer);
        close(ep);
        close(ev);
    }
}

/// The stack and the mappings are somewhere else at every boot, unless the
/// kernel was told not to (`aslr=off`, which the test passes together with
/// `--fixed-layout`).
fn layout() {
    let local = 0u8;
    let stack = &local as *const u8 as usize >> 24;
    let mapped = map(PAGE, RW) as usize >> 24;
    // Where both are without randomization, to 16 MiB. A random layout
    // lands there once in tens of millions of boots.
    let fixed = (stack, mapped) == (0x7f_ffff, 0x7e_ffff);
    if std::env::args().any(|a| a == "--fixed-layout") {
        check(
            "layout: aslr=off puts the stack and the mappings where they always were",
            fixed,
        );
    } else {
        check(
            "layout: the stack and the mappings move from boot to boot",
            !fixed,
        );
    }
}

/// The time on `clock` from the kernel itself, not from the vDSO.
fn now_from_kernel(clock: i32) -> u64 {
    let mut ts = TimeSpec::default();
    unsafe { syscall(nr::CLOCK_GETTIME, clock, &mut ts) };
    ts.sec as u64 * 1_000_000_000 + ts.nsec as u64
}

/// The C library reads the clock through the vDSO. What it reads there
/// and what the kernel answers must be one clock.
fn vdso() {
    const AT_SYSINFO_EHDR: u64 = 33;
    let image = unsafe { getauxval(AT_SYSINFO_EHDR) } as *const [u8; 4];
    check(
        "vdso: the kernel maps one and says where",
        !image.is_null() && unsafe { *image } == *b"\x7fELF",
    );
    for (name, clock) in [("wall", 0), ("monotonic", 1)] {
        let mut ordered = true;
        for _ in 0..1000 {
            let (before, here, after) = (
                now_from_kernel(clock),
                now(clock).unwrap_or(0),
                now_from_kernel(clock),
            );
            ordered &= before <= here && here <= after;
        }
        check(
            &format!("vdso: the {name} clock agrees with the kernel's"),
            ordered,
        );
    }
}

/// ARM64: a program reads the CPU's identification registers itself, as
/// Go's `golang.org/x/sys/cpu` does, and the kernel answers; what it
/// answers and `AT_HWCAP` agree.
#[cfg(target_arch = "aarch64")]
fn cpu_identity() {
    const AT_HWCAP: u64 = 16;
    const HWCAP_ATOMICS: u64 = 1 << 8;
    const HWCAP_CPUID: u64 = 1 << 11;
    let hwcap = unsafe { getauxval(AT_HWCAP) };
    check(
        "AT_HWCAP says the identification registers can be read",
        hwcap & HWCAP_CPUID != 0,
    );
    let isar0: u64;
    // SAFETY: an MRS the kernel answers, as HWCAP_CPUID promises.
    unsafe { std::arch::asm!("mrs {}, id_aa64isar0_el1", out(reg) isar0) };
    let pfr0: u64;
    unsafe { std::arch::asm!("mrs {}, id_aa64pfr0_el1", out(reg) pfr0) };
    check(
        "ID_AA64PFR0_EL1 says floating point and Advanced SIMD are there",
        (pfr0 >> 16) & 0xf != 0xf && (pfr0 >> 20) & 0xf != 0xf,
    );
    check(
        "AT_HWCAP and ID_AA64ISAR0_EL1 agree on the atomic instructions",
        ((isar0 >> 20) & 0xf >= 2) == (hwcap & HWCAP_ATOMICS != 0),
    );
    // Through the zero register: nothing to write, and no fault.
    unsafe { std::arch::asm!("mrs xzr, id_aa64isar1_el1") };
    check("a read into the zero register is answered too", true);
}

#[cfg(not(target_arch = "aarch64"))]
fn cpu_identity() {}

fn main() {
    if std::env::args().any(|a| a == "--clock-only") {
        // For the test that watches the system calls: nothing here may
        // need one to read the time.
        let mut last = 0;
        let mut reads = 0;
        for _ in 0..1000 {
            let mut tv = [0i64; 2];
            unsafe { gettimeofday(&mut tv, std::ptr::null_mut()) };
            let (wall, mono) = (now(0).unwrap_or(0), now(1).unwrap_or(0));
            if mono < last || wall / 1_000_000_000 < tv[0] as u64 {
                println!("FAIL: the clock went back");
                std::process::exit(1);
            }
            last = mono;
            reads += 3;
        }
        println!("clock: read {reads} times without going back");
        return;
    }
    let probe = Probe::new();
    vdso();
    layout();
    memory(&probe);
    descriptors(&probe);
    time();
    process();
    signals_and_futexes();
    events();
    cpu_identity();
    let (checks, failures) = (
        CHECKS.load(Ordering::Relaxed),
        FAILURES.load(Ordering::Relaxed),
    );
    println!("conform: {checks} checks, {failures} failed");
    std::process::exit(if failures == 0 { 0 } else { 1 });
}
