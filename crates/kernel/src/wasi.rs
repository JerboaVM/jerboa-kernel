//! Programs that are WebAssembly themselves: the system interface they
//! are compiled for, `wasi_snapshot_preview1`, over the kernel's own
//! system calls.
//!
//! Each function turns its arguments into those of one or two Linux calls
//! and the answer back. What a call takes by address and WASI has in
//! another shape (paths without a terminator, 32-bit vectors, `stat`)
//! goes through a few pages the kernel maps in the process, above every
//! address the program can have.
//!
//! The program has one thread and no signal handlers: WASI has neither. A
//! signal does to it what it does by default.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use jk_core::abi::errno::Errno;
use jk_hal::sync::Once;
use jk_hal::{TrapFrame, cpu, program};

use crate::loader::{Image, LoadError};
use crate::mm::{AddressSpace, Backing, Perm, Place};
use crate::uaccess::{self, get_u32, get_u64, put_u32, put_u64};
use crate::{syscall, trap};

/// The strings the program starts with, each with its terminator.
struct Strings {
    args: Vec<Vec<u8>>,
    env: Vec<Vec<u8>>,
}
static STRINGS: Once<Strings> = Once::new();

// The pages the kernel passes things to system calls in.
static SCRATCH: AtomicUsize = AtomicUsize::new(0);
const PATHS: [usize; 2] = [0, 0x2000];
const VECTORS: usize = 0x4000;
const SMALL: usize = 0x8000;
const ENTRIES: usize = 0x9000;
const SCRATCH_SIZE: usize = 0x11000;
const PATH_MAX: usize = 4096;
/// Vectors of one call, as Linux.
const IOV_MAX: usize = 1024;

fn scratch(at: usize) -> usize {
    SCRATCH.load(Ordering::Relaxed) + at
}

/// The descriptor WASI programs find their file system at: the first
/// after the standard three.
const ROOT: usize = 3;

/// Hands the module to the host and prepares what the program asks for.
pub fn load(
    space: &AddressSpace,
    image: &Image,
    args: &[String],
    env: &[String],
) -> Result<(), LoadError> {
    program::begin(image.len());
    let mut chunk = vec![0u8; 256 * 1024];
    let mut done = 0;
    while done < image.len() {
        let n = (image.len() - done).min(chunk.len());
        image.read(done, &mut chunk[..n])?;
        program::push(&chunk[..n]);
        done += n;
    }
    program::load().map_err(|_| LoadError::Program)?;
    let at = space
        .map(Place::Any, SCRATCH_SIZE, Perm::RW, Backing::Anonymous)
        .map_err(LoadError::Map)?;
    assert!(
        at >= program::SPAN,
        "the kernel's pages among the program's"
    );
    SCRATCH.store(at, Ordering::Relaxed);
    let strings = |from: &[String]| {
        let terminated = |s: &String| s.bytes().chain([0]).collect();
        from.iter().map(terminated).collect()
    };
    STRINGS.call_once(|| Strings {
        args: strings(args),
        env: strings(env),
    });
    Ok(())
}

/// The program, on the thread it runs on.
pub fn run() -> ! {
    // Its file system. Without a disk there is none, and the program is
    // told so when it asks what it has.
    if let Ok(path) = put_path(0, b"/") {
        let _ = linux(OPENAT, &[AT_FDCWD, path, O_DIRECTORY]);
    }
    program::run();
    linux(EXIT_GROUP, &[0]).ok();
    unreachable!("the program ended and still runs")
}

/// What is due before the program goes on: another thread's turn, a
/// signal, the end of the process.
pub fn before_return() {
    finish(&mut TrapFrame::new_user(RESUME, 0));
}

fn finish(frame: &mut TrapFrame) {
    cpu::irq_disable();
    trap::user_return(frame);
    cpu::irq_enable();
}

// The system calls, by their ARM64 numbers.
const DUP3: usize = 24;
const FCNTL: usize = 25;
const MKDIRAT: usize = 34;
const UNLINKAT: usize = 35;
const SYMLINKAT: usize = 36;
const LINKAT: usize = 37;
const FTRUNCATE: usize = 46;
const FALLOCATE: usize = 47;
const OPENAT: usize = 56;
const CLOSE: usize = 57;
const GETDENTS64: usize = 61;
const LSEEK: usize = 62;
const READ: usize = 63;
const WRITE: usize = 64;
const READV: usize = 65;
const WRITEV: usize = 66;
const PREADV: usize = 69;
const PWRITEV: usize = 70;
const PPOLL: usize = 73;
const READLINKAT: usize = 78;
const NEWFSTATAT: usize = 79;
const FSTAT: usize = 80;
const FSYNC: usize = 82;
const FDATASYNC: usize = 83;
const UTIMENSAT: usize = 88;
const EXIT_GROUP: usize = 94;
const CLOCK_GETTIME: usize = 113;
const CLOCK_GETRES: usize = 114;
const CLOCK_NANOSLEEP: usize = 115;
const SCHED_YIELD: usize = 124;
const KILL: usize = 129;
const RENAMEAT2: usize = 276;
const GETPID: usize = 172;
const SHUTDOWN: usize = 210;
const RECVMSG: usize = 212;
const SENDMSG: usize = 211;
const ACCEPT4: usize = 242;
const FADVISE64: usize = 223;
const GETRANDOM: usize = 278;

const AT_FDCWD: usize = -100isize as usize;
const AT_SYMLINK_NOFOLLOW: usize = 0x100;
const AT_REMOVEDIR: usize = 0x200;
const AT_SYMLINK_FOLLOW: usize = 0x400;

const O_WRONLY: usize = 1;
const O_RDWR: usize = 2;
const O_CREAT: usize = 0o100;
const O_EXCL: usize = 0o200;
const O_TRUNC: usize = 0o1000;
const O_APPEND: usize = 0o2000;
const O_NONBLOCK: usize = 0o4000;
const O_DSYNC: usize = 0o10000;
const O_DIRECTORY: usize = 0o40000;
const O_NOFOLLOW: usize = 0o100000;
const O_CLOEXEC: usize = 0o2000000;
const O_SYNC: usize = 0o4010000;

/// Where a frame starts: past the instruction that made the call, which
/// a call that has to run again goes back to.
const RESUME: usize = 4;

/// Makes a system call and does what is due after one.
fn linux(number: usize, args: &[usize]) -> Result<usize, Errno> {
    loop {
        let mut frame = TrapFrame::new_user(RESUME, 0);
        for (i, arg) in args.iter().enumerate() {
            frame.set_arg(i, *arg);
        }
        frame.set_arg(8, number);
        syscall::dispatch(&mut frame);
        finish(&mut frame);
        if frame.pc() != RESUME {
            continue;
        }
        let result = frame.syscall_args()[0] as isize;
        return if (-4095..0).contains(&result) {
            Err(Errno(-result as i32))
        } else {
            Ok(result as usize)
        };
    }
}

/// Calls a program must not make by number: they give it a second flow of
/// control, or change mappings it does not have.
fn refused(number: usize) -> bool {
    // brk, munmap, mremap, clone, execve, mmap, mprotect, clone3, and the
    // signal actions, stacks and returns.
    matches!(number, 214..=216 | 220..=222 | 226 | 435 | 132 | 134 | 139)
}

/// A call of the program. `number` is the function's in the hardware
/// layer's list; the result is a WASI error number, or for a system call
/// what Linux returns.
pub fn call(number: usize, args: &[u64]) -> i64 {
    let a = |i: usize| args[i] as usize;
    if number == 46 {
        if refused(a(0)) {
            return Errno::ENOSYS.to_return() as i64;
        }
        return match linux(a(0), &[a(1), a(2), a(3), a(4), a(5), a(6)]) {
            Ok(value) => value as i64,
            Err(e) => e.to_return() as i64,
        };
    }
    match wasi(number, &a) {
        Ok(()) => 0,
        Err(e) => i64::from(error(e)),
    }
}

fn wasi(number: usize, a: &dyn Fn(usize) -> usize) -> Result<(), Errno> {
    let strings = STRINGS.get().ok_or(Errno::ENOSYS)?;
    match number {
        0 => put_strings(&strings.args, a(0), a(1)),
        1 => put_sizes(&strings.args, a(0), a(1)),
        2 => put_strings(&strings.env, a(0), a(1)),
        3 => put_sizes(&strings.env, a(0), a(1)),
        4 => clock(CLOCK_GETRES, a(0), a(1)),
        5 => clock(CLOCK_GETTIME, a(0), a(2)),
        6 => done(FADVISE64, &[a(0), a(1), a(2), a(3)]),
        7 => done(FALLOCATE, &[a(0), 0, a(1), a(2)]),
        8 => done(CLOSE, &[a(0)]),
        9 => done(FDATASYNC, &[a(0)]),
        10 => fdstat(a(0), a(1)),
        11 => {
            const SETTABLE: usize = O_APPEND | O_NONBLOCK;
            let now = linux(FCNTL, &[a(0), F_GETFL])?;
            done(
                FCNTL,
                &[a(0), F_SETFL, now & !SETTABLE | status_flags(a(1))],
            )
        }
        // Rights are not kept: what a descriptor can do is what it was
        // opened for.
        12 => done(FCNTL, &[a(0), F_GETFL]),
        13 => {
            linux(FSTAT, &[a(0), scratch(SMALL)])?;
            put_filestat(a(1))
        }
        14 => done(FTRUNCATE, &[a(0), a(1)]),
        15 => {
            let times = put_times(a(1), a(2), a(3))?;
            done(UTIMENSAT, &[a(0), 0, times, 0])
        }
        16 => vectors(PREADV, a(0), a(1), a(2), Some(a(3)), a(4)),
        17 => {
            is_root(a(0))?;
            // A directory whose name is one byte long.
            uaccess::write(a(1), &[0, 0, 0, 0, 1, 0, 0, 0])
        }
        18 => {
            is_root(a(0))?;
            if a(2) < 1 {
                return Err(Errno::ENAMETOOLONG);
            }
            uaccess::write(a(1), b"/")
        }
        19 => vectors(PWRITEV, a(0), a(1), a(2), Some(a(3)), a(4)),
        20 => vectors(READV, a(0), a(1), a(2), None, a(3)),
        21 => readdir(a(0), a(1), a(2), a(3), a(4)),
        22 => {
            if a(0) != a(1) {
                linux(DUP3, &[a(0), a(1), 0])?;
                linux(CLOSE, &[a(0)])?;
            }
            Ok(())
        }
        // WASI's three origins are Linux's.
        23 => seek(a(0), a(1), a(2), a(3)),
        24 => done(FSYNC, &[a(0)]),
        25 => seek(a(0), 0, 1, a(1)),
        26 => vectors(WRITEV, a(0), a(1), a(2), None, a(3)),
        27 => {
            let path = get_path(0, a(0), a(1), a(2))?;
            done(MKDIRAT, &[a(0), path, 0o777])
        }
        28 => {
            let path = get_path(0, a(0), a(2), a(3))?;
            linux(NEWFSTATAT, &[a(0), path, scratch(SMALL), no_follow(a(1))])?;
            put_filestat(a(4))
        }
        29 => {
            let path = get_path(0, a(0), a(2), a(3))?;
            let times = put_times(a(4), a(5), a(6))?;
            done(UTIMENSAT, &[a(0), path, times, no_follow(a(1))])
        }
        30 => {
            let (from, to) = (
                get_path(0, a(0), a(2), a(3))?,
                get_path(1, a(4), a(5), a(6))?,
            );
            let flags = if a(1) & 1 != 0 { AT_SYMLINK_FOLLOW } else { 0 };
            done(LINKAT, &[a(0), from, a(4), to, flags])
        }
        31 => open(a),
        32 => {
            let path = get_path(0, a(0), a(1), a(2))?;
            let n = linux(READLINKAT, &[a(0), path, a(3), a(4)])?;
            uaccess::write_u32(a(5), n as u32)
        }
        33 => {
            let path = get_path(0, a(0), a(1), a(2))?;
            done(UNLINKAT, &[a(0), path, AT_REMOVEDIR])
        }
        34 => {
            let (from, to) = (
                get_path(0, a(0), a(1), a(2))?,
                get_path(1, a(3), a(4), a(5))?,
            );
            done(RENAMEAT2, &[a(0), from, a(3), to, 0])
        }
        35 => {
            let (target, path) = (
                put_path(0, &read_vec(a(0), a(1).min(PATH_MAX))?)?,
                get_path(1, a(2), a(3), a(4))?,
            );
            done(SYMLINKAT, &[target, a(2), path])
        }
        36 => {
            let path = get_path(0, a(0), a(1), a(2))?;
            done(UNLINKAT, &[a(0), path, 0])
        }
        37 => poll(a(0), a(1), a(2), a(3)),
        38 => {
            let me = linux(GETPID, &[])?;
            // WASI numbers the signals as Linux does.
            done(KILL, &[me, a(0)])
        }
        39 => {
            let (mut at, mut left) = (a(0), a(1));
            while left > 0 {
                let n = linux(GETRANDOM, &[at, left, 0])?;
                at += n;
                left -= n;
            }
            Ok(())
        }
        40 => done(SCHED_YIELD, &[]),
        41 => {
            let flags = if a(1) & 4 != 0 { O_NONBLOCK } else { 0 };
            let fd = linux(ACCEPT4, &[a(0), 0, 0, flags | O_CLOEXEC])?;
            uaccess::write_u32(a(2), fd as u32)
        }
        42 => {
            // Peek and wait-all, and "it was cut short" on the way back.
            let flags = if a(3) & 1 != 0 { 0x2 } else { 0 } | if a(3) & 2 != 0 { 0x100 } else { 0 };
            let header = message(a(1), a(2))?;
            let n = linux(RECVMSG, &[a(0), header, flags])?;
            let got = uaccess::read_u32(header + 48)?;
            uaccess::write_u32(a(4), n as u32)?;
            uaccess::write(a(5), &u16::from(got & 0x20 != 0).to_le_bytes())
        }
        43 => {
            const MSG_NOSIGNAL: usize = 0x4000;
            let header = message(a(1), a(2))?;
            let n = linux(SENDMSG, &[a(0), header, MSG_NOSIGNAL])?;
            uaccess::write_u32(a(4), n as u32)
        }
        44 => {
            // Bit 0 is reading, bit 1 writing; Linux counts from 0.
            let how = match a(1) {
                how @ 1..=3 => how - 1,
                _ => return Err(Errno::EINVAL),
            };
            done(SHUTDOWN, &[a(0), how])
        }
        45 => done(EXIT_GROUP, &[a(0)]),
        _ => Err(Errno::ENOSYS),
    }
}

fn done(number: usize, args: &[usize]) -> Result<(), Errno> {
    linux(number, args).map(|_| ())
}

/// The program is told of one directory it has: the root.
fn is_root(fd: usize) -> Result<(), Errno> {
    if fd != ROOT {
        return Err(Errno::EBADF);
    }
    done(FCNTL, &[fd, F_GETFL])
}

// ------------------------------------------------- arguments and strings

fn put_sizes(strings: &[Vec<u8>], count: usize, size: usize) -> Result<(), Errno> {
    uaccess::write_u32(count, strings.len() as u32)?;
    uaccess::write_u32(size, strings.iter().map(Vec::len).sum::<usize>() as u32)
}

fn put_strings(strings: &[Vec<u8>], pointers: usize, buf: usize) -> Result<(), Errno> {
    let mut at = buf;
    for (i, s) in strings.iter().enumerate() {
        uaccess::write_u32(pointers + i * 4, at as u32)?;
        uaccess::write(at, s)?;
        at += s.len();
    }
    Ok(())
}

/// Puts a path where a system call can read it; `n` of the two places.
fn put_path(n: usize, path: &[u8]) -> Result<usize, Errno> {
    if path.contains(&0) {
        return Err(Errno::EINVAL);
    }
    let at = scratch(PATHS[n]);
    uaccess::write(at, path)?;
    uaccess::write(at + path.len(), &[0])?;
    Ok(at)
}

/// The program's path, relative to its descriptor `fd`. Under the root it
/// is made absolute, which is how the kernel knows its own files (`/dev`).
fn get_path(n: usize, fd: usize, at: usize, len: usize) -> Result<usize, Errno> {
    if len >= PATH_MAX - 1 {
        return Err(Errno::ENAMETOOLONG);
    }
    let mut path = read_vec(at, len)?;
    if fd == ROOT && !path.is_empty() && path[0] != b'/' {
        path.insert(0, b'/');
    }
    put_path(n, &path)
}

fn read_vec(at: usize, len: usize) -> Result<Vec<u8>, Errno> {
    let mut out = vec![0u8; len];
    jk_hal::user::copy_in(&mut out, at).map_err(|_| Errno::EFAULT)?;
    Ok(out)
}

// ----------------------------------------------------------------- files

const F_GETFL: usize = 3;
const F_SETFL: usize = 4;

/// Linux's flags for WASI's descriptor flags.
fn status_flags(flags: usize) -> usize {
    [
        (1, O_APPEND),
        (2, O_DSYNC),
        (4, O_NONBLOCK),
        (8, O_SYNC),
        (16, O_SYNC),
    ]
    .iter()
    .filter(|(wasi, _)| flags & wasi != 0)
    .fold(0, |all, (_, linux)| all | linux)
}

fn no_follow(lookup: usize) -> usize {
    if lookup & 1 != 0 {
        0
    } else {
        AT_SYMLINK_NOFOLLOW
    }
}

fn open(a: &dyn Fn(usize) -> usize) -> Result<(), Errno> {
    const RIGHT_READ: usize = 1 << 1 | 1 << 14; // fd_read, fd_readdir
    const RIGHT_WRITE: usize = 1 << 6 | 1 << 8 | 1 << 22; // fd_write, allocate, set_size
    let path = get_path(0, a(0), a(2), a(3))?;
    let (oflags, rights) = (a(4), a(5));
    let mut flags = O_CLOEXEC | status_flags(a(7));
    for (wasi, linux) in [(1, O_CREAT), (2, O_DIRECTORY), (4, O_EXCL), (8, O_TRUNC)] {
        if oflags & wasi != 0 {
            flags |= linux;
        }
    }
    // A directory is opened to be read whatever is asked.
    if oflags & 2 == 0 {
        flags |= match (rights & RIGHT_READ != 0, rights & RIGHT_WRITE != 0) {
            (true, true) => O_RDWR,
            (false, true) => O_WRONLY,
            _ => 0,
        };
    }
    if a(1) & 1 == 0 {
        flags |= O_NOFOLLOW;
    }
    let fd = linux(OPENAT, &[a(0), path, flags, 0o666])?;
    uaccess::write_u32(a(8), fd as u32)
}

/// WASI's kind of file for the type bits of a mode.
fn file_type(mode: u32) -> u8 {
    match mode >> 12 {
        0o06 => 1,
        0o02 => 2,
        0o04 => 3,
        0o10 => 4,
        0o14 => 6,
        0o12 => 7,
        _ => 0,
    }
}

/// From the `struct stat` in the scratch page.
fn put_filestat(out: usize) -> Result<(), Errno> {
    let stat = uaccess::read::<128>(scratch(SMALL))?;
    let time = |at| get_u64(&stat, at) * 1_000_000_000 + get_u64(&stat, at + 8);
    let mut to = [0u8; 64];
    put_u64(&mut to, 0, get_u64(&stat, 0));
    put_u64(&mut to, 8, get_u64(&stat, 8));
    to[16] = file_type(get_u32(&stat, 16));
    put_u64(&mut to, 24, u64::from(get_u32(&stat, 20)));
    put_u64(&mut to, 32, get_u64(&stat, 48));
    put_u64(&mut to, 40, time(72));
    put_u64(&mut to, 48, time(88));
    put_u64(&mut to, 56, time(104));
    uaccess::write(out, &to)
}

fn fdstat(fd: usize, out: usize) -> Result<(), Errno> {
    let flags = linux(FCNTL, &[fd, F_GETFL])?;
    linux(FSTAT, &[fd, scratch(SMALL)])?;
    let kind = file_type(uaccess::read_u32(scratch(SMALL) + 16)?);
    let wasi = usize::from(flags & O_APPEND != 0)
        | usize::from(flags & O_DSYNC != 0) << 1
        | usize::from(flags & O_NONBLOCK != 0) << 2
        | usize::from(flags & O_SYNC == O_SYNC) << 4;
    // Every right that makes sense: a terminal is told apart by a
    // character device that cannot seek.
    const ALL: u64 = (1 << 30) - 1;
    const SEEK_TELL: u64 = 1 << 2 | 1 << 5;
    let mut rights = if kind == 2 { ALL & !SEEK_TELL } else { ALL };
    match flags & 3 {
        0 if kind != 3 => rights &= !(1 << 6),
        1 => rights &= !(1 << 1),
        _ => {}
    }
    let mut to = [0u8; 24];
    to[0] = kind;
    to[2] = wasi as u8;
    put_u64(&mut to, 8, rights);
    put_u64(&mut to, 16, ALL);
    uaccess::write(out, &to)
}

fn seek(fd: usize, offset: usize, whence: usize, out: usize) -> Result<(), Errno> {
    if whence > 2 {
        return Err(Errno::EINVAL);
    }
    let at = linux(LSEEK, &[fd, offset, whence])?;
    uaccess::write_u64(out, at as u64)
}

/// Two `timespec` for `utimensat`.
fn put_times(atim: usize, mtim: usize, flags: usize) -> Result<usize, Errno> {
    const UTIME_NOW: u64 = (1 << 30) - 1;
    const UTIME_OMIT: u64 = (1 << 30) - 2;
    let mut to = [0u8; 32];
    for (i, (ns, flags)) in [(atim, flags & 3), (mtim, flags >> 2 & 3)]
        .into_iter()
        .enumerate()
    {
        let (sec, nsec) = match flags {
            0 => (0, UTIME_OMIT),
            1 => (ns as u64 / 1_000_000_000, ns as u64 % 1_000_000_000),
            2 => (0, UTIME_NOW),
            _ => return Err(Errno::EINVAL),
        };
        put_u64(&mut to, i * 16, sec);
        put_u64(&mut to, i * 16 + 8, nsec);
    }
    let at = scratch(SMALL) + 0x200;
    uaccess::write(at, &to)?;
    Ok(at)
}

/// Writes the 64-bit form of `count` of the program's vectors.
fn put_vectors(iovs: usize, count: usize) -> Result<usize, Errno> {
    if count > IOV_MAX {
        return Err(Errno::EINVAL);
    }
    let from = read_vec(iovs, count * 8)?;
    let mut to = vec![0u8; count * 16];
    for i in 0..count {
        put_u64(&mut to, i * 16, u64::from(get_u32(&from, i * 8)));
        put_u64(&mut to, i * 16 + 8, u64::from(get_u32(&from, i * 8 + 4)));
    }
    uaccess::write(scratch(VECTORS), &to)?;
    Ok(scratch(VECTORS))
}

fn vectors(
    number: usize,
    fd: usize,
    iovs: usize,
    count: usize,
    offset: Option<usize>,
    out: usize,
) -> Result<(), Errno> {
    let n = if let (1, None) = (count, offset) {
        // One buffer, as almost always: nothing to rewrite.
        let v = uaccess::read::<8>(iovs)?;
        let plain = if number == READV { READ } else { WRITE };
        linux(
            plain,
            &[fd, get_u32(&v, 0) as usize, get_u32(&v, 4) as usize],
        )?
    } else {
        let v = put_vectors(iovs, count)?;
        linux(number, &[fd, v, count, offset.unwrap_or(0)])?
    };
    uaccess::write_u32(out, n as u32)
}

/// A `struct msghdr` with the program's vectors and nothing else.
fn message(iovs: usize, count: usize) -> Result<usize, Errno> {
    let v = put_vectors(iovs, count)?;
    let mut to = [0u8; 56];
    put_u64(&mut to, 16, v as u64);
    put_u64(&mut to, 24, count as u64);
    uaccess::write(scratch(SMALL), &to)?;
    Ok(scratch(SMALL))
}

/// Entries from `cookie` on, until the buffer is full: the last may be
/// cut short, which is how the program knows there is more.
fn readdir(fd: usize, buf: usize, len: usize, cookie: usize, out: usize) -> Result<(), Errno> {
    linux(LSEEK, &[fd, cookie, 0])?;
    let mut to: Vec<u8> = Vec::new();
    while to.len() < len {
        let n = linux(GETDENTS64, &[fd, scratch(ENTRIES), SCRATCH_SIZE - ENTRIES])?;
        if n == 0 {
            break;
        }
        let from = read_vec(scratch(ENTRIES), n)?;
        let mut at = 0;
        while at < n && to.len() < len {
            let size = usize::from(u16::from_le_bytes([from[at + 16], from[at + 17]]));
            let name = &from[at + 19..at + size];
            let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
            let mut entry = [0u8; 24];
            put_u64(&mut entry, 0, get_u64(&from, at + 8));
            put_u64(&mut entry, 8, get_u64(&from, at));
            put_u32(&mut entry, 16, name.len() as u32);
            // The kinds are the type bits of a mode.
            entry[20] = file_type(u32::from(from[at + 18]) << 12);
            to.extend_from_slice(&entry);
            to.extend_from_slice(name);
            at += size;
        }
    }
    to.truncate(len);
    uaccess::write(buf, &to)?;
    uaccess::write_u32(out, to.len() as u32)
}

// -------------------------------------------------------- time and waits

fn clock(number: usize, id: usize, out: usize) -> Result<(), Errno> {
    // Real, monotonic, the process's and the thread's: Linux's numbers.
    if id > 3 {
        return Err(Errno::EINVAL);
    }
    let at = scratch(SMALL);
    linux(number, &[id, at])?;
    let t = uaccess::read::<16>(at)?;
    uaccess::write_u64(out, get_u64(&t, 0) * 1_000_000_000 + get_u64(&t, 8))
}

fn poll(subscriptions: usize, events: usize, count: usize, out: usize) -> Result<(), Errno> {
    const POLLIN: u16 = 1;
    const POLLOUT: u16 = 4;
    const POLLERR: u16 = 8;
    const POLLHUP: u16 = 16;
    const POLLNVAL: u16 = 32;
    if count == 0 || count > IOV_MAX {
        return Err(Errno::EINVAL);
    }
    let subs = read_vec(subscriptions, count * 48)?;
    let sub = |i: usize| &subs[i * 48..(i + 1) * 48];
    let now = |id: usize| -> Result<u64, Errno> {
        linux(CLOCK_GETTIME, &[id, scratch(SMALL)])?;
        uaccess::read_timespec(scratch(SMALL))
    };
    // How long until the first clock, and which descriptors.
    let mut first: Option<u64> = None;
    let mut waits = Vec::with_capacity(count);
    let mut fds: Vec<u8> = Vec::new();
    for i in 0..count {
        let s = sub(i);
        match s[8] {
            0 => {
                let id = get_u32(s, 16) as usize;
                if id > 1 {
                    return Err(Errno::EINVAL);
                }
                let mut left = get_u64(s, 24);
                if s[40] & 1 != 0 {
                    left = left.saturating_sub(now(id)?);
                }
                first = Some(first.map_or(left, |f| f.min(left)));
                waits.push(left);
            }
            kind @ (1 | 2) => {
                fds.extend_from_slice(&get_u32(s, 16).to_le_bytes());
                let wanted = if kind == 1 { POLLIN } else { POLLOUT };
                fds.extend_from_slice(&wanted.to_le_bytes());
                fds.extend_from_slice(&[0; 2]);
                waits.push(0);
            }
            _ => return Err(Errno::EINVAL),
        }
    }
    let timeout = match first {
        Some(ns) => {
            uaccess::write_timespec(scratch(SMALL), ns)?;
            scratch(SMALL)
        }
        None => 0,
    };
    let polled = fds.len() / 8;
    let ready = if polled == 0 {
        linux(CLOCK_NANOSLEEP, &[1, 0, timeout, 0])?;
        0
    } else {
        uaccess::write(scratch(VECTORS), &fds)?;
        let n = linux(PPOLL, &[scratch(VECTORS), polled, timeout, 0, 8])?;
        fds = read_vec(scratch(VECTORS), fds.len())?;
        n
    };
    let (mut written, mut next) = (0, 0);
    for (i, wait) in waits.iter().enumerate() {
        let s = sub(i);
        let mut event = [0u8; 32];
        event[..8].copy_from_slice(&s[..8]);
        event[10] = s[8];
        if s[8] == 0 {
            // Every descriptor silent means the first clock has come.
            if ready > 0 || Some(*wait) != first {
                continue;
            }
        } else {
            let got = u16::from_le_bytes([fds[next * 8 + 6], fds[next * 8 + 7]]);
            next += 1;
            if got == 0 {
                continue;
            }
            if got & POLLNVAL != 0 {
                event[8..10].copy_from_slice(&error(Errno::EBADF).to_le_bytes());
            } else if got & POLLERR != 0 {
                event[8..10].copy_from_slice(&error(Errno::EIO).to_le_bytes());
            }
            // The size is a hint: that there is something.
            put_u64(&mut event, 16, 1);
            event[24] = u8::from(got & POLLHUP != 0);
        }
        uaccess::write(events + written * 32, &event)?;
        written += 1;
    }
    uaccess::write_u32(out, written as u32)
}

/// WASI's number for a Linux error: it numbers them by name.
fn error(e: Errno) -> u16 {
    match e.0 {
        7 => 1,    // E2BIG
        13 => 2,   // EACCES
        98 => 3,   // EADDRINUSE
        99 => 4,   // EADDRNOTAVAIL
        97 => 5,   // EAFNOSUPPORT
        11 => 6,   // EAGAIN
        114 => 7,  // EALREADY
        9 => 8,    // EBADF
        74 => 9,   // EBADMSG
        16 => 10,  // EBUSY
        125 => 11, // ECANCELED
        10 => 12,  // ECHILD
        103 => 13, // ECONNABORTED
        111 => 14, // ECONNREFUSED
        104 => 15, // ECONNRESET
        35 => 16,  // EDEADLK
        89 => 17,  // EDESTADDRREQ
        33 => 18,  // EDOM
        122 => 19, // EDQUOT
        17 => 20,  // EEXIST
        14 => 21,  // EFAULT
        27 => 22,  // EFBIG
        113 => 23, // EHOSTUNREACH
        43 => 24,  // EIDRM
        84 => 25,  // EILSEQ
        115 => 26, // EINPROGRESS
        4 => 27,   // EINTR
        22 => 28,  // EINVAL
        106 => 30, // EISCONN
        21 => 31,  // EISDIR
        40 => 32,  // ELOOP
        24 => 33,  // EMFILE
        31 => 34,  // EMLINK
        90 => 35,  // EMSGSIZE
        72 => 36,  // EMULTIHOP
        36 => 37,  // ENAMETOOLONG
        100 => 38, // ENETDOWN
        102 => 39, // ENETRESET
        101 => 40, // ENETUNREACH
        23 => 41,  // ENFILE
        105 => 42, // ENOBUFS
        19 => 43,  // ENODEV
        2 => 44,   // ENOENT
        8 => 45,   // ENOEXEC
        37 => 46,  // ENOLCK
        67 => 47,  // ENOLINK
        12 => 48,  // ENOMEM
        42 => 49,  // ENOMSG
        92 => 50,  // ENOPROTOOPT
        28 => 51,  // ENOSPC
        38 => 52,  // ENOSYS
        107 => 53, // ENOTCONN
        20 => 54,  // ENOTDIR
        39 => 55,  // ENOTEMPTY
        131 => 56, // ENOTRECOVERABLE
        88 => 57,  // ENOTSOCK
        95 => 58,  // EOPNOTSUPP
        25 => 59,  // ENOTTY
        6 => 60,   // ENXIO
        75 => 61,  // EOVERFLOW
        130 => 62, // EOWNERDEAD
        1 => 63,   // EPERM
        32 => 64,  // EPIPE
        71 => 65,  // EPROTO
        93 => 66,  // EPROTONOSUPPORT
        91 => 67,  // EPROTOTYPE
        34 => 68,  // ERANGE
        30 => 69,  // EROFS
        29 => 70,  // ESPIPE
        3 => 71,   // ESRCH
        116 => 72, // ESTALE
        110 => 73, // ETIMEDOUT
        26 => 74,  // ETXTBSY
        18 => 75,  // EXDEV
        _ => 29,   // EIO
    }
}
