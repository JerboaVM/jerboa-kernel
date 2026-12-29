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
use crate::uaccess::UserIo;
use crate::{arch, klog, report, trace};
use path::AT_FDCWD;

mod file;
mod mem;
mod net;
mod path;
mod poll;
mod sig;
mod sockopt;
mod task;
pub(crate) mod time;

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
                process.kill_by(SIGSEGV);
            }
            trace!(Syscall, "rt_sigreturn() -> pc {:#x}", frame.pc());
            return;
        }
        Some(info) if info.sys == Sys::Clone || info.sys == Sys::Fork => {
            // `fork` is `clone` with nothing shared and `SIGCHLD` at the end.
            let args = if info.sys == Sys::Fork {
                [usize::from(signal::SIGCHLD), 0, 0, 0, 0, 0]
            } else {
                args
            };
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
                report!(
                    crate::log::WARNING,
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
        Sys::Sendfile => file::sendfile(c, a[0], a[1], a[2], a[3]),
        Sys::Pread64 => path::pread(c, a[0], UserIo::buffer(a[1], a[2]), a[3]),
        Sys::Pwrite64 => path::pwrite(c, a[0], UserIo::buffer(a[1], a[2]), a[3]),
        Sys::Preadv => path::pread(c, a[0], UserIo::iovec(a[1], a[2])?, a[3]),
        Sys::Pwritev => path::pwrite(c, a[0], UserIo::iovec(a[1], a[2])?, a[3]),
        Sys::Lseek => path::lseek(c, a[0], a[1], a[2]),
        Sys::Close => file::close(c, a[0]),
        Sys::CloseRange => file::close_range(c, a[0], a[1], a[2]),
        Sys::Dup => file::dup(c, a[0], 0, false),
        Sys::Dup2 => file::dup2(c, a[0], a[1]),
        Sys::Dup3 => file::dup3(c, a[0], a[1], a[2]),
        Sys::Fcntl => file::fcntl(c, a[0], a[1], a[2]),
        Sys::Ioctl => file::ioctl(c, a[0], a[1], a[2]),
        Sys::Pipe => file::pipe(c, a[0], 0),
        Sys::Pipe2 => file::pipe(c, a[0], a[1]),
        Sys::Signalfd => file::signalfd(c, a[0], a[1], a[2], 0),
        Sys::Signalfd4 => file::signalfd(c, a[0], a[1], a[2], a[3]),
        Sys::Eventfd => file::eventfd(c, a[0], 0),
        Sys::Eventfd2 => file::eventfd(c, a[0], a[1]),
        Sys::InotifyInit => file::inotify_init(c, 0),
        Sys::InotifyInit1 => file::inotify_init(c, a[0]),
        Sys::InotifyAddWatch => path::inotify_add_watch(c, a[0], a[1], a[2]),
        Sys::InotifyRmWatch => path::inotify_rm_watch(c, a[0], a[1]),
        Sys::Open => path::open(c, AT_FDCWD, a[0], a[1], a[2]),
        Sys::Creat => path::open(c, AT_FDCWD, a[0], 0o1101, a[1]),
        Sys::Openat => path::open(c, a[0], a[1], a[2], a[3]),
        Sys::Stat => path::fstatat(c, AT_FDCWD, a[0], a[1], 0),
        Sys::Lstat => path::fstatat(c, AT_FDCWD, a[0], a[1], 0x100),
        Sys::Fstat => path::fstat(c, a[0], a[1]),
        Sys::Newfstatat => path::fstatat(c, a[0], a[1], a[2], a[3]),
        Sys::Statx => path::statx(c, a[0], a[1], a[2], a[4]),
        Sys::Access => path::access(c, AT_FDCWD, a[0], a[1], 0),
        Sys::Faccessat => path::access(c, a[0], a[1], a[2], 0),
        Sys::Faccessat2 => path::access(c, a[0], a[1], a[2], a[3]),
        Sys::Readlink => path::readlink(c, AT_FDCWD, a[0], a[1], a[2]),
        Sys::Readlinkat => path::readlink(c, a[0], a[1], a[2], a[3]),
        Sys::Getcwd => path::getcwd(c, a[0], a[1]),
        Sys::Chdir => path::chdir(c, a[0]),
        Sys::Fchdir => path::fchdir(c, a[0]),
        Sys::Mkdir => path::mkdir(c, AT_FDCWD, a[0], a[1]),
        Sys::Mkdirat => path::mkdir(c, a[0], a[1], a[2]),
        Sys::Rmdir => path::unlink(c, AT_FDCWD, a[0], 0x200),
        Sys::Unlink => path::unlink(c, AT_FDCWD, a[0], 0),
        Sys::Unlinkat => path::unlink(c, a[0], a[1], a[2]),
        Sys::Rename => path::rename(c, AT_FDCWD, a[0], AT_FDCWD, a[1], 0),
        Sys::Renameat => path::rename(c, a[0], a[1], a[2], a[3], 0),
        Sys::Renameat2 => path::rename(c, a[0], a[1], a[2], a[3], a[4]),
        Sys::Link => path::link(c, AT_FDCWD, a[0], AT_FDCWD, a[1], 0),
        Sys::Linkat => path::link(c, a[0], a[1], a[2], a[3], a[4]),
        Sys::Symlink => path::symlink(c, a[0], AT_FDCWD, a[1]),
        Sys::Symlinkat => path::symlink(c, a[0], a[1], a[2]),
        Sys::Chmod => path::chmod(c, AT_FDCWD, a[0], a[1], false),
        Sys::Fchmod => path::chmod(c, a[0], 0, a[1], true),
        Sys::Fchmodat => path::chmod(c, a[0], a[1], a[2], false),
        Sys::Chown => path::chown(c, AT_FDCWD, a[0], a[1], a[2], 0, false),
        Sys::Lchown => path::chown(c, AT_FDCWD, a[0], a[1], a[2], 0x100, false),
        Sys::Fchown => path::chown(c, a[0], 0, a[1], a[2], 0, true),
        Sys::Fchownat => path::chown(c, a[0], a[1], a[2], a[3], a[4], false),
        Sys::Utimensat => path::utimensat(c, a[0], a[1], a[2], a[3]),
        Sys::Truncate => path::truncate(c, a[0], a[1]),
        Sys::Ftruncate => path::ftruncate(c, a[0], a[1]),
        Sys::Fallocate => path::fallocate(c, a[0], a[1], a[2], a[3]),
        Sys::Fsync => path::fsync(c, a[0], false),
        Sys::Fdatasync => path::fsync(c, a[0], true),
        Sys::SyncFileRange => path::sync_file_range(c, a[0], a[1], a[2], a[3]),
        Sys::Sync => path::sync(),
        Sys::Syncfs => c.process.files.get(a[0]).and_then(|_| path::sync()),
        Sys::Getdents64 => path::getdents(c, a[0], a[1], a[2]),
        Sys::Statfs => path::statfs(c, a[0], a[1]),
        Sys::Fstatfs => path::fstatfs(c, a[0], a[1]),
        Sys::Flock => file::flock(c, a[0], a[1]),
        Sys::Fadvise64 | Sys::Readahead => c.process.files.get(a[0]).map(|_| 0),
        Sys::Umask => Ok(c.process.umask.swap(a[0] as u32 & 0o777, Ordering::Relaxed) as usize),
        // Sockets.
        Sys::Socket => net::socket(c, a[0], a[1], a[2]),
        Sys::Socketpair => net::socketpair(c, a[0], a[1], a[2], a[3]),
        Sys::Bind => net::bind(c, a[0], a[1], a[2]),
        Sys::Listen => net::listen(c, a[0], a[1]),
        Sys::Accept => net::accept(c, a[0], a[1], a[2], 0),
        Sys::Accept4 => net::accept(c, a[0], a[1], a[2], a[3]),
        Sys::Connect => net::connect(c, a[0], a[1], a[2]),
        Sys::Getsockname => net::getsockname(c, a[0], a[1], a[2]),
        Sys::Getpeername => net::getpeername(c, a[0], a[1], a[2]),
        Sys::Sendto => net::sendto(c, a[0], UserIo::buffer(a[1], a[2]), a[3], a[4], a[5]),
        Sys::Recvfrom => net::recvfrom(c, a[0], UserIo::buffer(a[1], a[2]), a[3], a[4], a[5]),
        Sys::Sendmsg => net::sendmsg(c, a[0], a[1], a[2]),
        Sys::Recvmsg => net::recvmsg(c, a[0], a[1], a[2]),
        Sys::Sendmmsg => net::sendmmsg(c, a[0], a[1], a[2], a[3]),
        Sys::Recvmmsg => net::recvmmsg(c, a[0], a[1], a[2], a[3], a[4]),
        Sys::Shutdown => net::shutdown(c, a[0], a[1]),
        Sys::Setsockopt => sockopt::setsockopt(c, a[0], a[1], a[2], a[3], a[4]),
        Sys::Getsockopt => sockopt::getsockopt(c, a[0], a[1], a[2], a[3], a[4]),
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
        Sys::MemfdCreate => mem::memfd_create(c, a[0], a[1]),
        Sys::Shmget => mem::shmget(c, a[0], a[1], a[2]),
        Sys::Shmat => mem::shmat(c, a[0], a[1], a[2]),
        Sys::Shmdt => mem::shmdt(c, a[0]),
        Sys::Shmctl => mem::shmctl(c, a[0], a[1], a[2]),
        Sys::Munmap => c.process.space.unmap(a[0], a[1]).map(|()| 0),
        Sys::Mprotect => mem::mprotect(c, a[0], a[1], a[2]),
        Sys::Mremap => mem::mremap(c, a),
        Sys::Madvise => mem::madvise(c, a[0], a[1], a[2]),
        Sys::Mincore => mem::mincore(c, a[0], a[1], a[2]),
        Sys::Mlock | Sys::Munlock | Sys::Mlockall | Sys::Munlockall => Ok(0),
        Sys::Msync => mem::msync(c, a),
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
        Sys::Clone | Sys::Fork => unreachable!("handled by dispatch"),
        Sys::Wait4 => task::wait4(c, a[0] as i32, a[1], a[2], a[3]),
        Sys::PidfdOpen => sig::pidfd_open(c, a[0], a[1]),
        Sys::PidfdSendSignal => sig::pidfd_send_signal(c, a[0], a[1], a[2], a[3]),
        Sys::Waitid => task::waitid(c, a[0], a[1], a[2], a[3], a[4]),
        Sys::Clone3 | Sys::Rseq | Sys::GetMempolicy => Err(Errno::ENOSYS),
        Sys::Futex => task::futex(c, a),
        Sys::SetTidAddress => {
            c.thread.user.clear_tid.store(a[0], Ordering::Release);
            Ok(c.thread.tid as usize)
        }
        Sys::SetRobustList => task::set_robust_list(c, a[0], a[1]),
        Sys::GetRobustList => task::get_robust_list(c, a[0], a[1], a[2]),
        Sys::Getpid => Ok(c.process.pid as usize),
        Sys::Getppid => Ok(c.process.ppid() as usize),
        Sys::Gettid => Ok(c.thread.tid as usize),
        Sys::Getuid => Ok(c.process.creds.lock().uid[0] as usize),
        Sys::Geteuid => Ok(c.process.creds.lock().uid[1] as usize),
        Sys::Getgid => Ok(c.process.creds.lock().gid[0] as usize),
        Sys::Getegid => Ok(c.process.creds.lock().gid[1] as usize),
        Sys::Getresuid => task::getres(c, false, a[0], a[1], a[2]),
        Sys::Getresgid => task::getres(c, true, a[0], a[1], a[2]),
        Sys::Setuid => task::setid(c, false, a[0]),
        Sys::Setgid => task::setid(c, true, a[0]),
        Sys::Setreuid => task::setres(c, false, [a[0], a[1], usize::MAX], true),
        Sys::Setregid => task::setres(c, true, [a[0], a[1], usize::MAX], true),
        Sys::Setresuid => task::setres(c, false, [a[0], a[1], a[2]], false),
        Sys::Setresgid => task::setres(c, true, [a[0], a[1], a[2]], false),
        Sys::Setfsuid => Ok(c.process.creds.lock().uid[1] as usize),
        Sys::Setfsgid => Ok(c.process.creds.lock().gid[1] as usize),
        Sys::Getgroups => task::getgroups(c, a[0], a[1]),
        Sys::Setgroups => task::setgroups(c, a[0], a[1]),
        Sys::Getpgid => task::group_of(c, a[0], false),
        Sys::Getsid => task::group_of(c, a[0], true),
        Sys::Getpgrp => task::group_of(c, 0, false),
        Sys::Setsid => task::setsid(c),
        Sys::Setpgid => task::setpgid(c, a[0], a[1]),
        Sys::ArchPrctl => task::arch_prctl(a[0], a[1]),
        Sys::Prctl => task::prctl(c, a[0], a[1]),
        Sys::Prlimit64 => task::prlimit(c, a[0], a[1], a[2], a[3]),
        Sys::Getrlimit => task::prlimit(c, 0, a[0], 0, a[1]),
        Sys::Setrlimit => task::prlimit(c, 0, a[0], a[1], 0),
        Sys::SchedYield => {
            sched::yield_now();
            Ok(0)
        }
        Sys::SchedGetaffinity => task::sched_getaffinity(c, a[0], a[1], a[2]),
        Sys::SchedSetaffinity => task::sched_setaffinity(c, a[0]),
        Sys::SchedSetscheduler => task::sched_set(c, a[0], Some(a[1]), a[2]),
        Sys::SchedSetparam => task::sched_set(c, a[0], None, a[1]),
        Sys::SchedGetscheduler => task::sched_getscheduler(c, a[0]),
        Sys::SchedGetparam => task::sched_getparam(c, a[0], a[1]),
        Sys::SchedGetPriorityMax => task::sched_get_priority_max(a[0]),
        Sys::SchedGetPriorityMin => task::sched_get_priority_min(a[0]),
        Sys::Getpriority => task::getpriority(c, a[0], a[1]),
        Sys::Setpriority => task::setpriority(c, a[0], a[1], a[2]),
        Sys::Setxattr
        | Sys::Lsetxattr
        | Sys::Getxattr
        | Sys::Lgetxattr
        | Sys::Removexattr
        | Sys::Lremovexattr => path::xattr(
            c,
            a[0],
            !matches!(sys, Sys::Lsetxattr | Sys::Lgetxattr | Sys::Lremovexattr),
            false,
        ),
        Sys::Listxattr | Sys::Llistxattr => path::xattr(c, a[0], sys == Sys::Listxattr, true),
        Sys::Fsetxattr | Sys::Fgetxattr | Sys::Fremovexattr => path::fxattr(c, a[0], false),
        Sys::Flistxattr => path::fxattr(c, a[0], true),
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
        Sys::TimerCreate => time::timer_create(c, a[0], a[1], a[2]),
        Sys::TimerSettime => time::timer_settime(c, a[0], a[1], a[2], a[3]),
        Sys::TimerGettime => time::timer_gettime(c, a[0], a[1]),
        Sys::TimerGetoverrun => time::timer_getoverrun(c, a[0]),
        Sys::TimerDelete => time::timer_delete(c, a[0]),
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
