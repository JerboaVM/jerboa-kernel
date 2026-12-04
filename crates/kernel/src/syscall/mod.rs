//! System calls.
//!
//! The table in `jk_core::abi::syscalls` says which calls exist and how
//! completely each is implemented; this module is the code behind it, one
//! file per area.

use core::sync::atomic::{AtomicU64, Ordering};

use alloc::sync::Arc;
use jk_core::abi::errno::Errno;
use jk_core::abi::syscalls::{self, Sys};
use jk_hal::TrapFrame;

use crate::process::Process;
use crate::sched::{self, Thread};
use crate::signal::{self, SIGSEGV};
use crate::{arch, klog, trace};

mod file;
mod mem;
mod poll;
mod sig;
mod task;
mod time;

type SysResult = Result<usize, Errno>;

/// Who makes the call.
pub struct Caller<'a> {
    pub thread: &'a Arc<Thread>,
    pub process: &'a Arc<Process>,
    /// The user stack pointer at the call.
    pub sp: usize,
}

/// Handles the system call in `frame` and stores its result there.
pub fn dispatch(frame: &mut TrapFrame) {
    let nr = frame.syscall_number();
    let args = frame.syscall_args();
    let thread = sched::current();
    let Some(process) = thread.process.clone() else {
        frame.set_return(Errno::ENOSYS.to_return());
        return;
    };
    let caller = Caller {
        thread: &thread,
        process: &process,
        sp: frame.sp(),
    };
    let result = match syscalls::lookup(arch::ARCH, nr) {
        // These two work on the registers themselves.
        Some(info) if info.sys == Sys::RtSigreturn => {
            if signal::sigreturn(frame).is_err() {
                klog!(
                    "{} (pid {}): bad signal frame on return from a handler",
                    process.name,
                    process.pid
                );
                process.begin_exit(128 + i32::from(SIGSEGV));
            }
            trace!(Syscall, "rt_sigreturn() -> pc {:#x}", frame.pc());
            return;
        }
        Some(info) if info.sys == Sys::Clone => {
            let result = task::clone(&caller, frame, args);
            trace!(
                Syscall,
                "clone({:#x}, {:#x}) = {:x?}", args[0], args[1], result
            );
            result
        }
        Some(info) => {
            let result = call(info.sys, args, &caller);
            trace!(
                Syscall,
                "{}({:#x}, {:#x}, {:#x}) = {:x?}", info.name, args[0], args[1], args[2], result
            );
            result
        }
        None => {
            // Report each missing call once: it is the list of what an
            // application needs that the kernel lacks, and a program that
            // retries one in a loop must not drown the console.
            static REPORTED: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
            let bit = 1u64 << (nr % 64);
            let seen = REPORTED
                .get(nr / 64)
                .is_none_or(|word| word.fetch_or(bit, Ordering::Relaxed) & bit != 0);
            if !seen {
                klog!(
                    "unimplemented system call {nr} (args {:#x} {:#x} {:#x})",
                    args[0],
                    args[1],
                    args[2]
                );
            }
            Err(Errno::ENOSYS)
        }
    };
    frame.set_return(match result {
        Ok(value) => value,
        // Interrupted before it did anything: whether it runs again or
        // fails with EINTR is decided when the signal is acted on.
        Err(e) if e == Errno::ERESTARTSYS || e == Errno::ERESTARTNOHAND => {
            thread
                .user
                .set_restart(nr, args[0], e == Errno::ERESTARTNOHAND);
            Errno::EINTR.to_return()
        }
        Err(errno) => errno.to_return(),
    });
}

fn call(sys: Sys, a: [usize; 6], c: &Caller) -> SysResult {
    match sys {
        // Files and descriptors.
        Sys::Read => file::read(c, a[0], a[1], a[2]),
        Sys::Write => file::write(c, a[0], a[1], a[2]),
        Sys::Readv => file::readv(c, a[0], a[1], a[2]),
        Sys::Writev => file::writev(c, a[0], a[1], a[2]),
        Sys::Pread64 | Sys::Pwrite64 | Sys::Lseek => file::no_position(c, a[0]),
        Sys::Close => c.process.files.close(a[0]).map(|()| 0),
        Sys::CloseRange => file::close_range(c, a[0], a[1], a[2]),
        Sys::Dup => file::dup(c, a[0], 0, false),
        Sys::Dup2 => file::dup2(c, a[0], a[1]),
        Sys::Dup3 => file::dup3(c, a[0], a[1], a[2]),
        Sys::Fcntl => file::fcntl(c, a[0], a[1], a[2]),
        Sys::Ioctl => file::ioctl(c, a[0], a[1], a[2]),
        Sys::Pipe => file::pipe(c, a[0], 0),
        Sys::Pipe2 => file::pipe(c, a[0], a[1]),
        Sys::Eventfd => file::eventfd(c, a[0], 0),
        Sys::Eventfd2 => file::eventfd(c, a[0], a[1]),
        Sys::Open => file::open(c, a[0], a[1]),
        Sys::Openat => file::open(c, a[1], a[2]),
        Sys::Stat | Sys::Lstat => file::stat_path(a[0], a[1]),
        Sys::Fstat => file::fstat(c, a[0], a[1]),
        Sys::Newfstatat => file::fstatat(c, a[0], a[1], a[2], a[3]),
        Sys::Statx => file::statx(c, a[0], a[1], a[2], a[4]),
        Sys::Access => file::access(a[0]),
        Sys::Faccessat | Sys::Faccessat2 => file::access(a[1]),
        Sys::Readlink => file::readlink(c, a[0], a[1], a[2]),
        Sys::Readlinkat => file::readlink(c, a[1], a[2], a[3]),
        Sys::Getcwd => file::getcwd(a[0], a[1]),
        Sys::Umask => Ok(c.process.umask.swap(a[0] as u32 & 0o777, Ordering::Relaxed) as usize),
        // Waiting for events.
        Sys::Poll => poll::poll(a[0], a[1], a[2] as i32),
        Sys::Ppoll => poll::ppoll(a[0], a[1], a[2], a[3], a[4]),
        Sys::Select => poll::select(a[0], a[1], a[2], a[3], a[4]),
        Sys::Pselect6 => poll::pselect(a[0], a[1], a[2], a[3], a[4], a[5]),
        Sys::EpollCreate => poll::epoll_create(
            c,
            if a[0] as i32 > 0 {
                Ok(0)
            } else {
                Err(Errno::EINVAL)
            },
        ),
        Sys::EpollCreate1 => poll::epoll_create(c, Ok(a[0])),
        Sys::EpollCtl => poll::epoll_ctl(c, a[0], a[1], a[2], a[3]),
        Sys::EpollWait => poll::epoll_wait(
            c,
            a[0],
            a[1],
            a[2],
            poll::Timeout::Millis(a[3] as i32),
            0,
            0,
        ),
        Sys::EpollPwait => poll::epoll_wait(
            c,
            a[0],
            a[1],
            a[2],
            poll::Timeout::Millis(a[3] as i32),
            a[4],
            a[5],
        ),
        Sys::EpollPwait2 => poll::epoll_wait(
            c,
            a[0],
            a[1],
            a[2],
            poll::Timeout::Timespec(a[3]),
            a[4],
            a[5],
        ),
        Sys::TimerfdCreate => poll::timerfd_create(c, a[0], a[1]),
        Sys::TimerfdSettime => poll::timerfd_settime(c, a[0], a[1], a[2], a[3]),
        Sys::TimerfdGettime => poll::timerfd_gettime(c, a[0], a[1]),
        // Memory.
        Sys::Brk => Ok(c.process.space.brk(a[0])),
        Sys::Mmap => mem::mmap(c, a),
        Sys::Munmap => c.process.space.unmap(a[0], a[1]).map(|()| 0),
        Sys::Mprotect => mem::mprotect(c, a[0], a[1], a[2]),
        Sys::Mremap => mem::mremap(c, a),
        Sys::Madvise => mem::madvise(c, a[0], a[1], a[2]),
        Sys::Mincore => mem::mincore(c, a[0], a[1], a[2]),
        Sys::Mlock | Sys::Munlock | Sys::Mlockall | Sys::Munlockall | Sys::Msync => Ok(0),
        Sys::Membarrier => mem::membarrier(a[0]),
        // Process and threads.
        Sys::Exit => {
            c.thread.user.begin_exit(a[0] as i32 & 0xff);
            Ok(0)
        }
        Sys::ExitGroup => {
            c.process.begin_exit(a[0] as i32 & 0xff);
            Ok(0)
        }
        Sys::Clone => unreachable!("handled by dispatch"),
        Sys::Clone3 | Sys::Rseq => Err(Errno::ENOSYS),
        Sys::Futex => task::futex(c, a),
        Sys::SetTidAddress => {
            c.thread.user.clear_tid.store(a[0], Ordering::Release);
            Ok(c.thread.tid as usize)
        }
        Sys::SetRobustList => task::set_robust_list(c, a[0], a[1]),
        Sys::GetRobustList => task::get_robust_list(c, a[0], a[1], a[2]),
        Sys::Getpid => Ok(c.process.pid as usize),
        Sys::Getppid => Ok(0),
        Sys::Gettid => Ok(c.thread.tid as usize),
        Sys::Getuid | Sys::Geteuid | Sys::Getgid | Sys::Getegid | Sys::Getgroups => Ok(0),
        Sys::Getresuid | Sys::Getresgid => task::getres(a[0], a[1], a[2]),
        Sys::Getpgid | Sys::Getsid => task::group_of(c, a[0]),
        Sys::Getpgrp => Ok(c.process.pid as usize),
        Sys::Setsid => Err(Errno::EPERM),
        Sys::ArchPrctl => task::arch_prctl(a[0], a[1]),
        Sys::Prctl => task::prctl(c, a[0], a[1]),
        Sys::Prlimit64 => task::prlimit(c, a[0], a[1], a[3]),
        Sys::Getrlimit => task::prlimit(c, 0, a[0], a[1]),
        Sys::Setrlimit => Ok(0),
        Sys::SchedYield => {
            sched::yield_now();
            Ok(0)
        }
        Sys::SchedGetaffinity => task::sched_getaffinity(c, a[0], a[1], a[2]),
        Sys::SchedSetaffinity => task::sched_setaffinity(c, a[0]),
        Sys::Getcpu => task::getcpu(a[0], a[1]),
        Sys::Getrusage => task::getrusage(c, a[0] as i32, a[1]),
        Sys::Times => task::times(c, a[0]),
        Sys::Sysinfo => task::sysinfo(a[0]),
        Sys::Capget => task::capget(a[0], a[1]),
        Sys::Uname => task::uname(a[0]),
        // Signals.
        Sys::RtSigaction => sig::sigaction(c, a[0], a[1], a[2], a[3]),
        Sys::RtSigprocmask => sig::sigprocmask(a[0], a[1], a[2], a[3]),
        Sys::RtSigreturn => unreachable!("handled by dispatch"),
        Sys::RtSigpending => sig::sigpending(a[0], a[1]),
        Sys::RtSigsuspend => sig::sigsuspend(a[0], a[1]),
        Sys::RtSigtimedwait => sig::sigtimedwait(a[0], a[1], a[2], a[3]),
        Sys::Sigaltstack => sig::sigaltstack(c, a[0], a[1]),
        Sys::Kill => sig::kill(c, a[0] as i32, a[1]),
        Sys::Tkill => sig::tgkill(c, None, a[0], a[1]),
        Sys::Tgkill => sig::tgkill(c, Some(a[0]), a[1], a[2]),
        Sys::Pause => sig::sigsuspend(0, 0),
        // Time.
        Sys::ClockGettime => time::clock_gettime(c, a[0], a[1]),
        Sys::ClockGetres => time::clock_getres(c, a[0], a[1]),
        Sys::ClockNanosleep => time::clock_nanosleep(a[0], a[1], a[2], a[3]),
        Sys::Nanosleep => time::clock_nanosleep(time::CLOCK_MONOTONIC, 0, a[0], a[1]),
        Sys::Gettimeofday => time::gettimeofday(a[0]),
        Sys::Time => time::time(a[0]),
        Sys::Setitimer => time::setitimer(c, a[0], a[1], a[2]),
        Sys::Getitimer => time::getitimer(c, a[0], a[1]),
        Sys::Alarm => time::alarm(c, a[0]),
        // System.
        Sys::Getrandom => task::getrandom(a[0], a[1], a[2]),
    }
}

/// The signal mask a call takes with its size, as `ppoll`, `epoll_pwait`
/// and `rt_sigsuspend` pass it. `None` for a null pointer.
fn read_sigset(addr: usize, size: usize) -> Result<Option<u64>, Errno> {
    if addr == 0 {
        return Ok(None);
    }
    if size != 8 {
        return Err(Errno::EINVAL);
    }
    crate::uaccess::read_u64(addr).map(Some)
}
