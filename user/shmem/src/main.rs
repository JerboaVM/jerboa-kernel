//! Memory shared between a process and the copies `fork` makes of it, as
//! a database server uses it: one anonymous region mapped before the
//! fork, segments found by name (`shm_open`) or by key (`shmget`), and
//! semaphores and futexes that live in that memory.
//!
//! Every check prints a line; the last line is `shmem: ok`.
//!
//! The C library is declared by hand: the test programs have no
//! dependencies, and musl is linked in by `std`.

use std::ffi::{CString, c_char, c_void};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;
const MAP_PRIVATE: i32 = 2;
const MAP_ANONYMOUS: i32 = 0x20;
const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;
const O_RDWR: i32 = 2;
const O_CREAT: i32 = 0o100;
const O_EXCL: i32 = 0o200;
const IPC_PRIVATE: i32 = 0;
const IPC_CREAT: i32 = 0o1000;
const IPC_EXCL: i32 = 0o2000;
const IPC_RMID: i32 = 0;
const IPC_STAT: i32 = 2;
const EEXIST: i32 = 17;
const ENOENT: i32 = 2;
const EINVAL: i32 = 22;
const FUTEX_WAIT: i32 = 0;
const FUTEX_WAKE: i32 = 1;
#[cfg(target_arch = "x86_64")]
const SYS_FUTEX: i64 = 202;
#[cfg(target_arch = "aarch64")]
const SYS_FUTEX: i64 = 98;

/// `struct shmid_ds` of a 64-bit Linux.
#[repr(C)]
struct ShmidDs {
    perm: [u8; 48],
    size: usize,
    atime: i64,
    dtime: i64,
    ctime: i64,
    cpid: i32,
    lpid: i32,
    nattch: u64,
    _unused: [u64; 2],
}

/// musl's `sem_t`.
#[repr(C)]
struct Sem([i32; 8]);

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
    fn pipe(fds: *mut i32) -> i32;
    fn read(fd: i32, buf: *mut c_void, len: usize) -> isize;
    fn write(fd: i32, buf: *const c_void, len: usize) -> isize;
    fn pread(fd: i32, buf: *mut c_void, len: usize, offset: i64) -> isize;
    fn close(fd: i32) -> i32;
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64)
    -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
    fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
    fn ftruncate(fd: i32, len: i64) -> i32;
    fn posix_fallocate(fd: i32, offset: i64, len: i64) -> i32;
    fn shm_open(name: *const c_char, flags: i32, mode: u32) -> i32;
    fn shm_unlink(name: *const c_char) -> i32;
    fn memfd_create(name: *const c_char, flags: u32) -> i32;
    fn shmget(key: i32, size: usize, flags: i32) -> i32;
    fn shmat(id: i32, addr: *const c_void, flags: i32) -> *mut c_void;
    fn shmdt(addr: *const c_void) -> i32;
    fn shmctl(id: i32, cmd: i32, buf: *mut ShmidDs) -> i32;
    fn sem_init(sem: *mut Sem, shared: i32, value: u32) -> i32;
    fn sem_wait(sem: *mut Sem) -> i32;
    fn sem_post(sem: *mut Sem) -> i32;
    fn syscall(number: i64, ...) -> i64;
    fn sysinfo(info: *mut SysInfo) -> i32;
    fn usleep(micros: u32) -> i32;
    fn __errno_location() -> *mut i32;
}

fn errno() -> i32 {
    // SAFETY: the C library's own thread-local.
    unsafe { *__errno_location() }
}

fn check(what: &str, ok: bool) {
    if !ok {
        println!("shmem: FAILED: {what} (errno {})", errno());
        std::process::exit(1);
    }
    println!("shmem: {what}");
}

fn spawn(child: impl FnOnce() -> i32) -> i32 {
    // SAFETY: the copy runs `child` and leaves without unwinding into
    // what the parent was doing.
    match unsafe { fork() } {
        0 => {
            let code = child();
            // SAFETY: ends the copy at once.
            unsafe { _exit(code) }
        }
        pid => pid,
    }
}

fn wait_for(pid: i32) -> i32 {
    let mut status = 0;
    // SAFETY: `status` is this function's own.
    assert_eq!(unsafe { waitpid(pid, &mut status, 0) }, pid);
    if status & 0x7f != 0 {
        1000 + (status & 0x7f)
    } else {
        (status >> 8) & 0xff
    }
}

fn make_pipe() -> (i32, i32) {
    let mut fds = [0i32; 2];
    // SAFETY: two descriptors fit.
    assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
    (fds[0], fds[1])
}

fn tell(fd: i32) {
    // SAFETY: one byte of a literal.
    unsafe { write(fd, b"x".as_ptr().cast(), 1) };
}

fn hear(fd: i32) {
    let mut byte = [0u8; 1];
    // SAFETY: one byte fits.
    unsafe { read(fd, byte.as_mut_ptr().cast(), 1) };
}

fn map(len: usize, flags: i32, fd: i32) -> *mut u8 {
    // SAFETY: a new mapping the kernel places.
    let at = unsafe {
        mmap(
            std::ptr::null_mut(),
            len,
            PROT_READ | PROT_WRITE,
            flags,
            fd,
            0,
        )
    };
    if at == MAP_FAILED {
        println!("shmem: FAILED: mmap (errno {})", errno());
        std::process::exit(1);
    }
    at.cast()
}

fn free_pages() -> u64 {
    // SAFETY: zeroes are a valid `SysInfo`, and the kernel fills it.
    let mut info: SysInfo = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    assert_eq!(unsafe { sysinfo(&mut info) }, 0);
    info.freeram / 4096
}

fn futex(word: &AtomicU32, op: i32, value: u32) -> i64 {
    // SAFETY: the word is valid; no timeout.
    unsafe { syscall(SYS_FUTEX, word.as_ptr(), op, value, 0usize, 0usize, 0u32) }
}

const LEN: usize = 1 << 20;

fn main() {
    // What the kernel keeps for the next process once it has had as many
    // at once as this test makes (their stacks in the kernel) is not what
    // is counted at the end.
    let warm: Vec<i32> = (0..8).map(|_| spawn(|| 0)).collect();
    for pid in warm {
        wait_for(pid);
    }
    let start = free_pages();
    if std::env::args().nth(1).is_some_and(|a| a == "rounds") {
        // Round after round of the same, each with a megabyte that eight
        // copies write all of: what is free settles, where memory that
        // was not given back would take 256 pages a round.
        let mut free = Vec::new();
        for _ in 0..12 {
            let shared = map(LEN, MAP_SHARED | MAP_ANONYMOUS, -1);
            let children: Vec<i32> = (0..8)
                .map(|n| {
                    spawn(move || {
                        for page in 0..LEN / 4096 {
                            // SAFETY: inside the mapping.
                            unsafe { *shared.add(page * 4096 + n) = 1 };
                        }
                        0
                    })
                })
                .collect();
            for pid in children {
                wait_for(pid);
            }
            // SAFETY: this process's mapping.
            unsafe { munmap(shared.cast(), LEN) };
            free.push(free_pages());
        }
        let late = &free[4..];
        let spread = late.iter().max().unwrap() - late.iter().min().unwrap();
        println!("shmem: pages free after each round: {free:?}");
        check("what is free settles", spread < 128);
        println!("shmem: ok");
        return;
    }

    // Anonymous: mapped before the fork, the same memory after it.
    let shared = map(LEN, MAP_SHARED | MAP_ANONYMOUS, -1);
    let private = map(LEN, MAP_PRIVATE | MAP_ANONYMOUS, -1);
    let (r, w) = make_pipe();
    let (r2, w2) = make_pipe();
    // SAFETY: both mappings are a megabyte of this process.
    unsafe {
        *shared.add(5) = 1;
        *private.add(5) = 1;
    }
    let child = spawn(|| {
        // SAFETY: as above, in the copy.
        unsafe {
            *shared.add(5) += 10;
            *shared.add(LEN - 1) = 77;
            *private.add(5) += 10;
        }
        tell(w);
        hear(r2);
        // SAFETY: as above.
        i32::from(unsafe { *shared.add(4096 * 9) })
    });
    hear(r);
    // SAFETY: as above.
    let (seen, last, own) = unsafe { (*shared.add(5), *shared.add(LEN - 1), *private.add(5)) };
    // SAFETY: as above.
    unsafe { *shared.add(4096 * 9) = 33 };
    tell(w2);
    check(
        "what the copy writes to shared memory the parent sees",
        seen == 11 && last == 77,
    );
    check("and private memory stays private", own == 1);
    check(
        "what the parent writes after the fork the copy sees",
        wait_for(child) == 33,
    );

    // Its permissions changed and changed back: still the same memory.
    // SAFETY: the mapping is this process's.
    let changed = unsafe {
        mprotect(shared.cast(), LEN, PROT_READ) == 0
            && mprotect(shared.cast(), LEN, PROT_READ | PROT_WRITE) == 0
    };
    // SAFETY: as above.
    unsafe { *shared.add(64) = 9 };
    let child = spawn(|| {
        // SAFETY: as above.
        unsafe { *shared.add(65) = *shared.add(64) + 1 };
        0
    });
    wait_for(child);
    // SAFETY: as above.
    check(
        "after mprotect and back it is still shared",
        changed && unsafe { *shared.add(65) } == 10,
    );

    // A futex in it: a copy sleeps on the word, this process wakes it.
    // SAFETY: the mapping outlives the reference and is aligned.
    let word = unsafe { &*(shared.add(4096) as *const AtomicU32) };
    let child = spawn(|| {
        while word.load(Ordering::SeqCst) == 0 {
            futex(word, FUTEX_WAIT, 0);
        }
        word.load(Ordering::SeqCst) as i32
    });
    // Until the copy sleeps there is nobody to wake.
    let mut woken = 0;
    for _ in 0..2000 {
        // SAFETY: plain call.
        unsafe { usleep(500) };
        if futex(word, FUTEX_WAKE, 0) == 0 {
            // Nothing to count: a wake of none.
        }
        word.store(5, Ordering::SeqCst);
        woken = futex(word, FUTEX_WAKE, 1);
        if woken == 1 {
            break;
        }
        word.store(0, Ordering::SeqCst);
    }
    check(
        "a futex in shared memory is one futex for both",
        woken == 1 && wait_for(child) == 5,
    );

    // A semaphore in it: eight copies, one counter, no update lost.
    // SAFETY: room for both in the mapping, aligned.
    let (sem, counter) = unsafe {
        (
            shared.add(8192) as *mut Sem,
            &*(shared.add(8192 + 64) as *const AtomicU64),
        )
    };
    // SAFETY: `sem` points at zeroed shared memory.
    assert_eq!(unsafe { sem_init(sem, 1, 1) }, 0);
    let children: Vec<i32> = (0..8)
        .map(|_| {
            spawn(|| {
                for _ in 0..2000 {
                    // SAFETY: the semaphore lives in memory all share.
                    unsafe { sem_wait(sem) };
                    // Not atomic on purpose: the semaphore is what
                    // keeps the two halves together.
                    let seen = counter.load(Ordering::Relaxed);
                    std::hint::spin_loop();
                    counter.store(seen + 1, Ordering::Relaxed);
                    // SAFETY: as above.
                    unsafe { sem_post(sem) };
                }
                0
            })
        })
        .collect();
    let ended: i32 = children.iter().map(|pid| wait_for(*pid)).sum();
    check(
        "a semaphore in shared memory excludes across processes",
        ended == 0 && counter.load(Ordering::Relaxed) == 16_000,
    );
    // SAFETY: both are this process's mappings.
    unsafe {
        munmap(shared.cast(), LEN);
        munmap(private.cast(), LEN);
    }

    // By name.
    let name = CString::new("/jk-shmem-test").unwrap();
    // SAFETY: a valid name.
    let fd = unsafe { shm_open(name.as_ptr(), O_RDWR | O_CREAT | O_EXCL, 0o600) };
    check("shm_open makes a segment", fd >= 0);
    // SAFETY: plain calls.
    check(
        "and a second one of the same name is EEXIST",
        unsafe { shm_open(name.as_ptr(), O_RDWR | O_CREAT | O_EXCL, 0o600) } == -1
            && errno() == EEXIST,
    );
    // SAFETY: this process's descriptor.
    check(
        "it is given a size",
        unsafe { ftruncate(fd, LEN as i64) } == 0
            && unsafe { posix_fallocate(fd, 0, LEN as i64) } == 0
            && std::fs::metadata("/dev/shm/jk-shmem-test").is_ok_and(|m| m.len() == LEN as u64),
    );
    let named = map(LEN, MAP_SHARED, fd);
    for page in 0..LEN / 4096 {
        // SAFETY: inside the mapping.
        unsafe { *named.add(page * 4096 + 1) = 1 };
    }
    let child = spawn(|| {
        // Found again by its name, mapped somewhere else.
        // SAFETY: a valid name.
        let fd = unsafe { shm_open(name.as_ptr(), O_RDWR, 0) };
        if fd < 0 {
            return 1;
        }
        let again = map(LEN, MAP_SHARED, fd);
        // SAFETY: a megabyte of the copy's own mapping.
        unsafe {
            *again.add(100) = 42;
            *again.add(LEN - 4096) = 43;
        }
        // A private mapping of it reads it and writes for itself.
        let own = map(LEN, MAP_PRIVATE, fd);
        // SAFETY: as above.
        let read = unsafe { *own.add(100) };
        // SAFETY: as above.
        unsafe { *own.add(101) = 99 };
        i32::from(read != 42)
    });
    let code = wait_for(child);
    // SAFETY: a megabyte of this process's mapping.
    let (a, b, c) = unsafe { (*named.add(100), *named.add(LEN - 4096), *named.add(101)) };
    check(
        "a copy that opens it by name writes the same memory",
        code == 0 && a == 42 && b == 43 && c == 0,
    );
    let mut byte = [0u8; 1];
    // SAFETY: one byte fits.
    let got = unsafe { pread(fd, byte.as_mut_ptr().cast(), 1, 100) };
    check(
        "read finds what was written through the mapping",
        got == 1 && byte[0] == 42,
    );
    // SAFETY: plain calls.
    check(
        "unlinked, the name is gone and the memory is not",
        unsafe { shm_unlink(name.as_ptr()) } == 0
            && unsafe { shm_open(name.as_ptr(), O_RDWR, 0) } == -1
            && errno() == ENOENT
            && unsafe { *named.add(100) } == 42,
    );
    // SAFETY: this process's mapping and descriptor.
    unsafe {
        munmap(named.cast(), LEN);
        close(fd);
    }

    // Without a name.
    let label = CString::new("jk").unwrap();
    // SAFETY: a valid name.
    let fd = unsafe { memfd_create(label.as_ptr(), 1) };
    // SAFETY: this process's descriptor and a literal.
    let filled = fd >= 0
        && unsafe { write(fd, b"memory".as_ptr().cast(), 6) } == 6
        && unsafe { ftruncate(fd, 8192) } == 0;
    let mem = map(8192, MAP_SHARED, fd);
    // SAFETY: two pages of this process's mapping.
    let text = unsafe { std::slice::from_raw_parts(mem, 6) };
    check(
        "memfd_create: a file that is memory",
        filled && text == b"memory",
    );
    // SAFETY: this process's mapping and descriptor.
    unsafe {
        munmap(mem.cast(), 8192);
        close(fd);
    }

    // By key.
    // SAFETY: plain calls.
    let id = unsafe { shmget(0x4a4b, LEN, IPC_CREAT | IPC_EXCL | 0o600) };
    check("shmget makes a segment for a key", id >= 0);
    // SAFETY: plain calls.
    check(
        "the key finds it again, and cannot be made twice",
        unsafe { shmget(0x4a4b, LEN, 0) } == id
            && unsafe { shmget(0x4a4b, LEN, IPC_CREAT | IPC_EXCL | 0o600) } == -1
            && errno() == EEXIST
            && unsafe { shmget(0x4a4c, LEN, 0) } == -1
            && errno() == ENOENT,
    );
    // SAFETY: plain call.
    let seg = unsafe { shmat(id, std::ptr::null(), 0) } as *mut u8;
    check("shmat maps it", seg as usize != usize::MAX);
    // Every page of it, so that it is missed at the end if it stays.
    for page in 0..LEN / 4096 {
        // SAFETY: inside the segment.
        unsafe { *seg.add(page * 4096) = 1 };
    }
    let (r3, w3) = make_pipe();
    let (r4, w4) = make_pipe();
    let child = spawn(|| {
        // SAFETY: the segment is attached in the copy as in the parent.
        unsafe { *seg.add(7) = 21 };
        tell(w3);
        hear(r4);
        0
    });
    hear(r3);
    // SAFETY: zeroes are a valid `ShmidDs`.
    let mut info: ShmidDs = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is this function's own.
    let stat = unsafe { shmctl(id, IPC_STAT, &mut info) };
    // SAFETY: the segment is attached.
    check(
        "the copy has it attached too, and says so",
        stat == 0 && info.nattch == 2 && info.size == LEN && unsafe { *seg.add(7) } == 21,
    );
    tell(w4);
    wait_for(child);
    // SAFETY: as above.
    unsafe { shmctl(id, IPC_STAT, &mut info) };
    check("when the copy ends its attachment goes", info.nattch == 1);
    // SAFETY: plain calls.
    check(
        "removed, it lasts until it is detached",
        unsafe { shmctl(id, IPC_RMID, std::ptr::null_mut()) } == 0
            && unsafe { *seg.add(7) } == 21
            && unsafe { shmget(0x4a4b, LEN, 0) } == -1
            && unsafe { shmdt(seg.cast()) } == 0
            && unsafe { shmat(id, std::ptr::null(), 0) } as usize == usize::MAX
            && errno() == EINVAL,
    );
    // SAFETY: plain calls.
    let anonymous = unsafe { shmget(IPC_PRIVATE, 4096, 0o600) };
    // SAFETY: plain calls.
    check(
        "a segment with no key",
        anonymous >= 0
            && anonymous != id
            && unsafe { shmctl(anonymous, IPC_RMID, std::ptr::null_mut()) } == 0,
    );

    let end = free_pages();
    // Either of the two segments written whole above is 256 pages; what
    // the kernel keeps ready for the next process is a few dozen.
    check("all of it given back", start.saturating_sub(end) < 160);
    println!("shmem: ok");
}
