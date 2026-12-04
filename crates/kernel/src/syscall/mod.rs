//! System calls.

use core::sync::atomic::{AtomicU64, Ordering};
use alloc::vec;

use jk_core::abi::errno::Errno;
use jk_core::abi::syscalls::{self, Sys};
use jk_hal::addr::PAGE_SIZE;
use jk_hal::{TrapFrame, user};

use crate::mm::{Backing, Perm};
use crate::process::Process;
use crate::{arch, sched, trace};

type SysResult = Result<usize, Errno>;

/// Handles the system call in `frame` and stores its result there.
pub fn dispatch(frame: &mut TrapFrame) {
    let nr = frame.syscall_number();
    let args = frame.syscall_args();
    let Some(process) = sched::current_process() else {
        frame.set_return(Errno::ENOSYS.to_return());
        return;
    };
    let result = match syscalls::lookup(arch::ARCH, nr) {
        Some(info) => {
            let result = call(info.sys, args, &process);
            trace!(Syscall, "{}({:#x}, {:#x}, {:#x}) = {:x?}", info.name, args[0], args[1], args[2], result);
            result
        }
        None => {
            // Report each missing call once: it is the list of what an
            // application needs that the kernel lacks, and a program that
            // retries one in a loop must not drown the console.
            static REPORTED: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
            let bit = 1u64 << (nr % 64);
            let seen = REPORTED.get(nr / 64).is_none_or(|word| word.fetch_or(bit, Ordering::Relaxed) & bit != 0);
            if !seen || nr >= 512 {
                crate::klog!("unimplemented system call {nr} (args {:#x} {:#x} {:#x})", args[0], args[1], args[2]);
            }
            Err(Errno::ENOSYS)
        }
    };
    frame.set_return(match result {
        Ok(value) => value,
        Err(errno) => errno.to_return(),
    });
}

fn call(sys: Sys, a: [usize; 6], process: &Process) -> SysResult {
    match sys {
        Sys::Read => match a[0] {
            0 => Ok(0),
            _ => Err(Errno::EBADF),
        },
        Sys::Write => write(a[0], a[1], a[2]),
        Sys::Writev => writev(a[0], a[1], a[2]),
        Sys::Close => match a[0] {
            0..=2 => Ok(0),
            _ => Err(Errno::EBADF),
        },
        Sys::Ioctl => Err(Errno::ENOTTY),
        Sys::Poll | Sys::Ppoll => poll(a[0], a[1]),
        Sys::Readlinkat | Sys::Readlink => Err(Errno::ENOENT),
        Sys::Brk => Ok(process.space.brk(a[0])),
        Sys::Mmap => mmap(process, a),
        Sys::Munmap => process.space.unmap(a[0], a[1]).map(|()| 0),
        Sys::Mprotect => process.space.protect(a[0], a[1], Perm(a[2] as u8 & 7)).map(|()| 0),
        Sys::Madvise => Ok(0),
        Sys::Exit | Sys::ExitGroup => {
            process.begin_exit(a[0] as i32 & 0xff);
            Ok(0)
        }
        Sys::Getpid => Ok(process.pid as usize),
        Sys::Gettid | Sys::SetTidAddress => Ok(sched::current().tid as usize),
        Sys::Getuid | Sys::Geteuid | Sys::Getgid | Sys::Getegid => Ok(0),
        Sys::SetRobustList => Ok(0),
        Sys::ArchPrctl => arch_prctl(a[0], a[1]),
        Sys::Prlimit64 => prlimit(a[2], a[3]),
        Sys::RtSigaction | Sys::RtSigprocmask | Sys::Sigaltstack => Ok(0),
        Sys::ClockGettime => clock_gettime(a[1]),
        Sys::Uname => uname(a[0]),
        Sys::Getrandom => getrandom(a[0], a[1]),
    }
}

/// Most bytes one `write` moves through the kernel at a time.
const IO_CHUNK: usize = 4096;

fn write(fd: usize, buf: usize, len: usize) -> SysResult {
    if !(1..=2).contains(&fd) {
        return Err(Errno::EBADF);
    }
    let mut chunk = vec![0u8; IO_CHUNK.min(len)];
    let mut done = 0;
    while done < len {
        let n = (len - done).min(IO_CHUNK);
        if user::copy_in(&mut chunk[..n], buf + done).is_err() {
            // What was written before the bad address counts, as on Linux.
            return if done > 0 { Ok(done) } else { Err(Errno::EFAULT) };
        }
        jk_hal::console::write(&chunk[..n]);
        done += n;
    }
    Ok(done)
}

fn writev(fd: usize, iov: usize, count: usize) -> SysResult {
    if count > 1024 {
        return Err(Errno::EINVAL);
    }
    let mut total = 0;
    for i in 0..count {
        let mut entry = [0u8; 16];
        user::copy_in(&mut entry, iov + i * 16).map_err(|_| Errno::EFAULT)?;
        let (base, len) = (read_usize(&entry, 0), read_usize(&entry, 8));
        let n = write(fd, base, len)?;
        total += n;
        if n < len {
            break;
        }
    }
    Ok(total)
}

fn read_usize(bytes: &[u8], off: usize) -> usize {
    let mut v = [0u8; 8];
    v.copy_from_slice(&bytes[off..off + 8]);
    usize::from_le_bytes(v)
}

/// Clears `revents` of every entry: nothing is ready and nothing is invalid.
fn poll(fds: usize, count: usize) -> SysResult {
    if count > 1024 {
        return Err(Errno::EINVAL);
    }
    for i in 0..count {
        user::copy_out(fds + i * 8 + 6, &[0, 0]).map_err(|_| Errno::EFAULT)?;
    }
    Ok(0)
}

const MAP_PRIVATE: usize = 0x02;
const MAP_FIXED: usize = 0x10;
const MAP_ANONYMOUS: usize = 0x20;
const MAP_FIXED_NOREPLACE: usize = 0x10_0000;

fn mmap(process: &Process, a: [usize; 6]) -> SysResult {
    let (addr, len, prot, flags) = (a[0], a[1], a[2], a[3]);
    if flags & MAP_ANONYMOUS == 0 {
        return Err(Errno::ENODEV);
    }
    if flags & MAP_PRIVATE == 0 {
        return Err(Errno::EINVAL);
    }
    if len == 0 || len > jk_hal::addr::USER_END {
        return Err(Errno::EINVAL);
    }
    let fixed = (flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0).then_some(addr);
    if fixed.is_some_and(|a| a % PAGE_SIZE != 0) {
        return Err(Errno::EINVAL);
    }
    process.space.map(fixed, len, Perm(prot as u8 & 7), Backing::Anonymous)
}

#[cfg(target_arch = "x86_64")]
fn arch_prctl(code: usize, value: usize) -> SysResult {
    const ARCH_SET_FS: usize = 0x1002;
    match code {
        ARCH_SET_FS if value < jk_hal::addr::USER_END => {
            jk_hal::thread::set_current_tls(value);
            Ok(0)
        }
        ARCH_SET_FS => Err(Errno::EPERM),
        _ => Err(Errno::EINVAL),
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn arch_prctl(_code: usize, _value: usize) -> SysResult {
    Err(Errno::ENOSYS)
}

fn prlimit(new: usize, old: usize) -> SysResult {
    let _ = new;
    if old != 0 {
        // RLIM_INFINITY for both the soft and the hard limit.
        user::copy_out(old, &[0xff; 16]).map_err(|_| Errno::EFAULT)?;
    }
    Ok(0)
}

fn clock_gettime(ts: usize) -> SysResult {
    let ns = jk_hal::time::now_ns();
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&(ns / 1_000_000_000).to_le_bytes());
    out[8..].copy_from_slice(&(ns % 1_000_000_000).to_le_bytes());
    user::copy_out(ts, &out).map_err(|_| Errno::EFAULT)?;
    Ok(0)
}

fn uname(buf: usize) -> SysResult {
    // Six fields of 65 bytes: sysname, nodename, release, version, machine,
    // domainname. Programs compare `release` with the Linux version they
    // need, so it names the Linux ABI level this kernel aims at.
    let mut out = [0u8; 65 * 6];
    let fields = ["Linux", "jerboa", "6.6.0-jerboa", concat!("Jerboa kernel ", env!("CARGO_PKG_VERSION")), arch::NAME, "(none)"];
    for (i, field) in fields.iter().enumerate() {
        out[i * 65..i * 65 + field.len()].copy_from_slice(field.as_bytes());
    }
    user::copy_out(buf, &out).map_err(|_| Errno::EFAULT)?;
    Ok(0)
}

fn getrandom(buf: usize, len: usize) -> SysResult {
    let len = len.min(256);
    let mut bytes = [0u8; 256];
    crate::random::fill(&mut bytes[..len]);
    user::copy_out(buf, &bytes[..len]).map_err(|_| Errno::EFAULT)?;
    Ok(len)
}
