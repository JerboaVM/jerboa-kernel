//! File locks as programs use them: `flock`, which belongs to an open
//! file, and the record locks of `fcntl`, which belong to a process or,
//! asked the newer way, to an open file.
//!
//! `locks DIR` checks what one process can see: two opens of a file are
//! two parties for `flock` and for the open-file locks, and a thread
//! that waits is let in when the lock is given up. `locks DIR fork` adds
//! what takes two processes. Every check prints a line; the last line is
//! `locks: ok`.
//!
//! The C library is declared by hand: the test programs have no
//! dependencies, and musl is linked in by `std`.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

const LOCK_SH: i32 = 1;
const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;
const LOCK_UN: i32 = 8;
const F_GETLK: i32 = 5;
const F_SETLK: i32 = 6;
const F_SETLKW: i32 = 7;
const F_OFD_GETLK: i32 = 36;
const F_OFD_SETLK: i32 = 37;
const F_RDLCK: i16 = 0;
const F_WRLCK: i16 = 1;
const F_UNLCK: i16 = 2;
const EAGAIN: i32 = 11;
const EBADF: i32 = 9;
const EINVAL: i32 = 22;

/// `struct flock` of a 64-bit Linux.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct Flock {
    kind: i16,
    whence: i16,
    start: i64,
    len: i64,
    pid: i32,
}

unsafe extern "C" {
    fn flock(fd: i32, op: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn getpid() -> i32;
    fn _exit(code: i32) -> !;
    fn pipe(fds: *mut i32) -> i32;
    fn read(fd: i32, buf: *mut u8, len: usize) -> isize;
    fn write(fd: i32, buf: *const u8, len: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn dup(fd: i32) -> i32;
}

fn ok(what: &str) {
    println!("locks: {what}");
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// `flock`, as 0 or the error.
fn whole(f: &File, op: i32) -> i32 {
    // SAFETY: a descriptor and a number.
    if unsafe { flock(f.as_raw_fd(), op) } == 0 {
        0
    } else {
        errno()
    }
}

fn range(kind: i16, start: i64, len: i64) -> Flock {
    Flock {
        kind,
        whence: 0,
        start,
        len,
        pid: 0,
    }
}

/// A record lock command, as 0 or the error; the structure is the
/// kernel's answer afterwards.
fn record(fd: i32, cmd: i32, lock: &mut Flock) -> i32 {
    // SAFETY: `lock` is the structure the command reads and writes.
    if unsafe { fcntl(fd, cmd, lock as *mut Flock) } == 0 {
        0
    } else {
        errno()
    }
}

fn open(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap()
}

fn whole_file(path: &Path) {
    let a = open(path);
    let b = open(path);
    assert_eq!(whole(&a, LOCK_EX), 0);
    assert_eq!(whole(&b, LOCK_EX | LOCK_NB), EAGAIN);
    assert_eq!(whole(&b, LOCK_SH | LOCK_NB), EAGAIN);
    // Another descriptor of the same open file is the same party.
    // SAFETY: a descriptor that is open.
    let twin = unsafe { dup(a.as_raw_fd()) };
    // SAFETY: as above.
    assert_eq!(unsafe { flock(twin, LOCK_EX | LOCK_NB) }, 0);
    // From all to shared lets a reader in, and no writer.
    assert_eq!(whole(&a, LOCK_SH), 0);
    assert_eq!(whole(&b, LOCK_SH | LOCK_NB), 0);
    assert_eq!(whole(&b, LOCK_EX | LOCK_NB), EAGAIN);
    // Which cost b what it held: a change is a giving up and a taking.
    assert_eq!(whole(&a, LOCK_EX | LOCK_NB), 0);
    assert_eq!(whole(&a, LOCK_UN), 0);
    assert_eq!(whole(&b, LOCK_EX | LOCK_NB), 0);
    assert_eq!(whole(&b, LOCK_UN), 0);
    assert_eq!(whole(&a, 3), EINVAL);
    // The lock goes with the last descriptor of the open file, not with
    // the first.
    assert_eq!(whole(&a, LOCK_EX), 0);
    drop(a);
    assert_eq!(whole(&b, LOCK_EX | LOCK_NB), EAGAIN);
    // SAFETY: the descriptor made above.
    unsafe { close(twin) };
    assert_eq!(whole(&b, LOCK_EX | LOCK_NB), 0);
    ok("flock is one lock per open file, shared or not, gone with its last descriptor");
}

fn waiting(path: &Path) {
    let a = open(path);
    assert_eq!(whole(&a, LOCK_EX), 0);
    let got = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(Barrier::new(2));
    let waiter = {
        let (got, ready, path) = (got.clone(), ready.clone(), path.to_owned());
        thread::spawn(move || {
            let b = open(&path);
            ready.wait();
            assert_eq!(whole(&b, LOCK_EX), 0);
            got.store(true, Ordering::SeqCst);
            // And the record locks wait the same way.
            let mut all = range(F_WRLCK, 0, 0);
            assert_eq!(record(b.as_raw_fd(), F_OFD_SETLK + 1, &mut all), 0);
        })
    };
    let mut mine = range(F_WRLCK, 0, 0);
    assert_eq!(record(a.as_raw_fd(), F_OFD_SETLK, &mut mine), 0);
    ready.wait();
    // Long enough for the thread to be asleep in the kernel; if it is
    // not yet, the check below still holds and what follows still works.
    thread::sleep(Duration::from_millis(100));
    assert!(!got.load(Ordering::SeqCst), "the lock was held");
    assert_eq!(whole(&a, LOCK_UN), 0);
    while !got.load(Ordering::SeqCst) {
        thread::yield_now();
    }
    let mut none = range(F_UNLCK, 0, 0);
    assert_eq!(record(a.as_raw_fd(), F_OFD_SETLK, &mut none), 0);
    waiter.join().unwrap();
    ok("a thread that waits for a lock gets it when it is given up");
}

fn per_open_file(path: &Path) {
    let a = open(path);
    let b = open(path);
    let (fa, fb) = (a.as_raw_fd(), b.as_raw_fd());
    assert_eq!(record(fa, F_OFD_SETLK, &mut range(F_WRLCK, 100, 50)), 0);
    assert_eq!(
        record(fb, F_OFD_SETLK, &mut range(F_RDLCK, 149, 10)),
        EAGAIN
    );
    assert_eq!(record(fb, F_OFD_SETLK, &mut range(F_RDLCK, 150, 10)), 0);
    // Who is in the way: the range, the kind, and no process.
    let mut asked = range(F_WRLCK, 0, 0);
    assert_eq!(record(fb, F_OFD_GETLK, &mut asked), 0);
    assert_eq!(
        asked,
        Flock {
            kind: F_WRLCK,
            whence: 0,
            start: 100,
            len: 50,
            pid: -1
        }
    );
    // A hole in the middle of what is held.
    assert_eq!(record(fa, F_OFD_SETLK, &mut range(F_UNLCK, 110, 10)), 0);
    assert_eq!(record(fb, F_OFD_SETLK, &mut range(F_WRLCK, 110, 10)), 0);
    assert_eq!(record(fb, F_OFD_SETLK, &mut range(F_WRLCK, 109, 1)), EAGAIN);
    assert_eq!(record(fb, F_OFD_SETLK, &mut range(F_WRLCK, 120, 1)), EAGAIN);
    // Nothing free asks to be told so.
    let mut free = range(F_WRLCK, 1000, 10);
    assert_eq!(record(fa, F_OFD_GETLK, &mut free), 0);
    assert_eq!(free.kind, F_UNLCK);
    // The record locks and flock do not know of each other.
    assert_eq!(whole(&b, LOCK_EX | LOCK_NB), 0);
    assert_eq!(whole(&b, LOCK_UN), 0);
    // Questions the kernel refuses.
    let mut bad = range(F_WRLCK, 0, 0);
    bad.pid = 1;
    assert_eq!(record(fa, F_OFD_SETLK, &mut bad), EINVAL);
    assert_eq!(record(fa, F_OFD_SETLK, &mut range(F_WRLCK, -1, 1)), EINVAL);
    assert_eq!(record(fa, F_OFD_SETLK, &mut range(7, 0, 1)), EINVAL);
    let reader = File::open(path).unwrap();
    assert_eq!(
        record(reader.as_raw_fd(), F_OFD_SETLK, &mut range(F_WRLCK, 0, 1)),
        EBADF
    );
    drop(a);
    // With the open file went all it held.
    assert_eq!(record(fb, F_OFD_SETLK, &mut range(F_WRLCK, 0, 0)), 0);
    ok("ranges are locked per open file, cut and asked about, and go when it is closed");
}

fn per_process(path: &Path) {
    let a = open(path);
    let b = open(path);
    let (fa, fb) = (a.as_raw_fd(), b.as_raw_fd());
    // One process is one party, through whatever descriptor.
    assert_eq!(record(fa, F_SETLK, &mut range(F_WRLCK, 0, 10)), 0);
    assert_eq!(record(fb, F_SETLK, &mut range(F_WRLCK, 5, 10)), 0);
    let mut asked = range(F_WRLCK, 0, 0);
    assert_eq!(record(fb, F_GETLK, &mut asked), 0);
    assert_eq!(asked.kind, F_UNLCK, "a process is not in its own way");
    // An open file's lock sees the process's, and says whose it is.
    let c = open(path);
    let mut asked = range(F_RDLCK, 0, 0);
    assert_eq!(record(c.as_raw_fd(), F_OFD_GETLK, &mut asked), 0);
    // SAFETY: a call without arguments.
    let me = unsafe { getpid() };
    assert_eq!(
        (asked.kind, asked.start, asked.len, asked.pid),
        (F_WRLCK, 0, 15, me)
    );
    // Closing any descriptor of the file gives up everything the process
    // held on it: the rule that surprises everybody once.
    drop(b);
    let mut asked = range(F_RDLCK, 0, 0);
    assert_eq!(record(c.as_raw_fd(), F_OFD_GETLK, &mut asked), 0);
    assert_eq!(asked.kind, F_UNLCK);
    drop(a);
    ok("a process's ranges are its own through any descriptor, and go when it closes one");
}

/// Runs `child` in a copy of the process and returns the copy's number.
fn copy(child: impl FnOnce() -> i32) -> i32 {
    // SAFETY: the copy runs `child` and ends; it never returns to the
    // caller's frames.
    match unsafe { fork() } {
        0 => {
            let code = child();
            // SAFETY: ends the copy without running the parent's exit
            // handlers a second time.
            unsafe { _exit(code) }
        }
        pid if pid > 0 => pid,
        _ => panic!("fork: {}", std::io::Error::last_os_error()),
    }
}

fn wait(pid: i32) -> i32 {
    let mut status = 0;
    // SAFETY: `status` is where the answer goes.
    assert_eq!(unsafe { waitpid(pid, &mut status, 0) }, pid);
    status
}

fn two_processes(path: &Path) {
    let f = open(path);
    let fd = f.as_raw_fd();
    let (mut up, mut down) = ([0i32; 2], [0i32; 2]);
    // SAFETY: two ints each.
    unsafe {
        assert_eq!(pipe(up.as_mut_ptr()), 0);
        assert_eq!(pipe(down.as_mut_ptr()), 0);
    }
    assert_eq!(record(fd, F_SETLK, &mut range(F_WRLCK, 0, 100)), 0);
    assert_eq!(whole(&f, LOCK_EX), 0);
    let child = copy(|| {
        // The copy has the descriptors and none of the record locks.
        if record(fd, F_SETLK, &mut range(F_WRLCK, 50, 100)) != EAGAIN {
            return 1;
        }
        let mut asked = range(F_WRLCK, 50, 100);
        // SAFETY: a call without arguments.
        let parent = unsafe { libc_getppid() };
        if record(fd, F_GETLK, &mut asked) != 0 || asked.pid != parent || asked.len != 100 {
            return 2;
        }
        if record(fd, F_SETLK, &mut range(F_WRLCK, 100, 100)) != 0 {
            return 3;
        }
        // It has the open file, so the flock is as much its own: a new
        // open of the file is locked out, and it can give the lock up.
        let own = open(path);
        if whole(&own, LOCK_EX | LOCK_NB) != EAGAIN {
            return 4;
        }
        // SAFETY: the descriptor inherited.
        if unsafe { flock(fd, LOCK_UN) } != 0 || whole(&own, LOCK_EX | LOCK_NB) != 0 {
            return 5;
        }
        // Tell the parent the locks are held, and hold them until told.
        let mut byte = [1u8];
        // SAFETY: one byte each way.
        unsafe {
            write(up[1], byte.as_ptr(), 1);
            read(down[0], byte.as_mut_ptr(), 1);
        }
        // Ending with the locks held is how they are given up. Closing
        // `own` would give up the ranges first, by the rule above, and
        // then the end of the process would have nothing to prove.
        std::mem::forget(own);
        0
    });
    let mut byte = [0u8];
    // SAFETY: one byte.
    assert_eq!(unsafe { read(up[0], byte.as_mut_ptr(), 1) }, 1);
    let mut asked = range(F_RDLCK, 100, 1);
    assert_eq!(record(fd, F_GETLK, &mut asked), 0);
    assert_eq!(
        (asked.kind, asked.start, asked.len, asked.pid),
        (F_WRLCK, 100, 100, child)
    );
    assert_eq!(record(fd, F_SETLK, &mut range(F_RDLCK, 150, 1)), EAGAIN);
    // The copy gave up the flock both had and took its own.
    let again = open(path);
    assert_eq!(whole(&again, LOCK_SH | LOCK_NB), EAGAIN);
    // Wait for the range in a thread, then let the copy end: its end is
    // what lets the thread in.
    let waiter = thread::spawn(move || {
        let mut lock = range(F_WRLCK, 150, 10);
        assert_eq!(record(fd, F_SETLKW, &mut lock), 0);
    });
    thread::sleep(Duration::from_millis(50));
    // SAFETY: one byte.
    unsafe { write(down[1], byte.as_ptr(), 1) };
    assert_eq!(wait(child), 0, "the copy's checks");
    waiter.join().unwrap();
    assert_eq!(whole(&again, LOCK_SH | LOCK_NB), 0);
    // SAFETY: descriptors made above.
    unsafe {
        for fd in up.into_iter().chain(down) {
            close(fd);
        }
    }
    ok("two processes exclude each other, say who holds what, and a process's end frees its locks");
}

unsafe extern "C" {
    #[link_name = "getppid"]
    fn libc_getppid() -> i32;
}

/// Many processes add to a number in a file, each under a lock: with the
/// lock every addition counts.
fn counted(path: &Path, with: i32) {
    use std::os::unix::fs::FileExt;
    const PROCESSES: usize = 6;
    const ROUNDS: usize = 200;
    let f = open(path);
    f.set_len(0).unwrap();
    f.write_all_at(&0u64.to_le_bytes(), 0).unwrap();
    let children: Vec<i32> = (0..PROCESSES)
        .map(|_| {
            copy(|| {
                // Its own open: a party of its own for flock.
                let f = open(path);
                for _ in 0..ROUNDS {
                    if with == F_SETLKW {
                        if record(f.as_raw_fd(), F_SETLKW, &mut range(F_WRLCK, 0, 8)) != 0 {
                            return 1;
                        }
                    } else if whole(&f, LOCK_EX) != 0 {
                        return 1;
                    }
                    let mut n = [0u8; 8];
                    f.read_exact_at(&mut n, 0).unwrap();
                    let n = u64::from_le_bytes(n) + 1;
                    thread::yield_now();
                    f.write_all_at(&n.to_le_bytes(), 0).unwrap();
                    if with == F_SETLKW {
                        if record(f.as_raw_fd(), F_SETLK, &mut range(F_UNLCK, 0, 8)) != 0 {
                            return 2;
                        }
                    } else if whole(&f, LOCK_UN) != 0 {
                        return 2;
                    }
                }
                0
            })
        })
        .collect();
    for child in children {
        assert_eq!(wait(child), 0);
    }
    let mut n = [0u8; 8];
    f.read_exact_at(&mut n, 0).unwrap();
    assert_eq!(u64::from_le_bytes(n), (PROCESSES * ROUNDS) as u64);
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args.next().unwrap_or_else(|| "/work".into());
    let forks = args.next().as_deref() == Some("fork");
    std::fs::create_dir_all(&dir).unwrap();
    let path = Path::new(&dir).join("locked");
    whole_file(&path);
    waiting(&path);
    per_open_file(&path);
    per_process(&path);
    if forks {
        two_processes(&path);
        counted(&path, F_SETLKW);
        counted(&path, LOCK_EX);
        ok("six processes add to one number twelve hundred times under each kind of lock");
    }
    println!("locks: ok");
}
