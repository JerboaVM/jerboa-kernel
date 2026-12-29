//! Descriptors: reading, writing, duplicating and the calls that make
//! them out of nothing.

use alloc::sync::Arc;

use jk_core::abi::errno::Errno;
use jk_core::filelock::{self, Owner};

use super::{Caller, SysResult};
use crate::fs::{self, O_CLOEXEC, O_NONBLOCK, O_RDWR, O_WRONLY, OpenFile, eventfd, lock, pipe};
use crate::uaccess::{self, UserIo};

pub fn read(c: &Caller, fd: usize, buf: usize, len: usize) -> SysResult {
    c.process.files.get(fd)?.read(&mut UserIo::buffer(buf, len))
}

pub fn write(c: &Caller, fd: usize, buf: usize, len: usize) -> SysResult {
    c.process
        .files
        .get(fd)?
        .write(&mut UserIo::buffer(buf, len))
}

pub fn readv(c: &Caller, fd: usize, iov: usize, count: usize) -> SysResult {
    let file = c.process.files.get(fd)?;
    file.read(&mut UserIo::iovec(iov, count)?)
}

pub fn writev(c: &Caller, fd: usize, iov: usize, count: usize) -> SysResult {
    let file = c.process.files.get(fd)?;
    file.write(&mut UserIo::iovec(iov, count)?)
}

/// Closes a descriptor. The process's record locks on the file go with
/// it, whichever descriptor of the file this is.
pub fn close(c: &Caller, fd: usize) -> SysResult {
    forget_locks(c, fd);
    c.process.files.close(fd).map(|()| 0)
}

fn forget_locks(c: &Caller, fd: usize) {
    if lock::any()
        && let Ok(open) = c.process.files.get(fd)
    {
        lock::closed_by(c.process.pid, &open.file);
    }
}

/// `flock`.
pub fn flock(c: &Caller, fd: usize, op: usize) -> SysResult {
    const LOCK_SH: usize = 1;
    const LOCK_EX: usize = 2;
    const LOCK_NB: usize = 4;
    const LOCK_UN: usize = 8;
    let open = c.process.files.get(fd)?;
    let mode = match op & !LOCK_NB {
        LOCK_SH => Some(false),
        LOCK_EX => Some(true),
        LOCK_UN => None,
        _ => return Err(Errno::EINVAL),
    };
    lock::flock(&open, mode, op & LOCK_NB == 0).map(|()| 0)
}

/// The record locks of `fcntl`: `struct flock` at `arg` says what.
fn record_lock(c: &Caller, fd: usize, cmd: usize, arg: usize) -> SysResult {
    const F_RDLCK: u16 = 0;
    const F_WRLCK: u16 = 1;
    const F_UNLCK: u16 = 2;
    let open = c.process.files.get(fd)?;
    let raw = uaccess::read::<32>(arg)?;
    let kind = u16::from_le_bytes([raw[0], raw[1]]);
    let whence = u16::from_le_bytes([raw[2], raw[3]]);
    let start = uaccess::get_u64(&raw, 8) as i64;
    let len = uaccess::get_u64(&raw, 16) as i64;
    let pid = u32::from_le_bytes([raw[24], raw[25], raw[26], raw[27]]);
    let per_open = matches!(cmd, F_OFD_GETLK | F_OFD_SETLK | F_OFD_SETLKW);
    let owner = if per_open {
        // The field is for the answer; Linux wants it clear in the question.
        if pid != 0 {
            return Err(Errno::EINVAL);
        }
        Owner::Description(lock::description(&open))
    } else {
        Owner::Process(c.process.pid)
    };
    let base = match whence {
        0 => 0,
        1 => *open.pos.lock() as i64,
        2 => open.file.size()? as i64,
        _ => return Err(Errno::EINVAL),
    };
    let span = filelock::span(base, start, len).ok_or(Errno::EINVAL)?;
    if matches!(cmd, F_GETLK | F_OFD_GETLK) {
        let exclusive = match kind {
            F_RDLCK => false,
            F_WRLCK => true,
            _ => return Err(Errno::EINVAL),
        };
        let mut out = raw;
        match lock::conflict(&open, owner, span, exclusive) {
            Some(held) => {
                let kind = if held.exclusive { F_WRLCK } else { F_RDLCK };
                let len = if held.end == u64::MAX {
                    0
                } else {
                    held.end - held.start + 1
                };
                let pid = match held.owner {
                    Owner::Process(pid) => pid,
                    Owner::Description(_) => u32::MAX,
                };
                out[..2].copy_from_slice(&kind.to_le_bytes());
                out[2..4].copy_from_slice(&0u16.to_le_bytes());
                out[8..16].copy_from_slice(&held.start.to_le_bytes());
                out[16..24].copy_from_slice(&len.to_le_bytes());
                out[24..28].copy_from_slice(&pid.to_le_bytes());
            }
            None => out[..2].copy_from_slice(&F_UNLCK.to_le_bytes()),
        }
        uaccess::write(arg, &out)?;
        return Ok(0);
    }
    // A lock that reads needs a descriptor that reads, and so for writing.
    let mode = match kind {
        F_RDLCK if open.readable() => Some(false),
        F_WRLCK if open.writable() => Some(true),
        F_RDLCK | F_WRLCK => return Err(Errno::EBADF),
        F_UNLCK => None,
        _ => return Err(Errno::EINVAL),
    };
    let wait = matches!(cmd, F_SETLKW | F_OFD_SETLKW);
    lock::set(&open, owner, span, mode, wait).map(|()| 0)
}

const F_GETLK: usize = 5;
const F_SETLK: usize = 6;
const F_SETLKW: usize = 7;
const F_OFD_GETLK: usize = 36;
const F_OFD_SETLK: usize = 37;
const F_OFD_SETLKW: usize = 38;

pub fn close_range(c: &Caller, first: usize, last: usize, flags: usize) -> SysResult {
    const CLOSE_RANGE_CLOEXEC: usize = 4;
    if first > last || flags & !CLOSE_RANGE_CLOEXEC != 0 {
        return Err(Errno::EINVAL);
    }
    let last = last.min(fs::MAX_FDS - 1);
    for fd in first..=last {
        // Descriptors that are not open are skipped, not errors.
        let _ = if flags & CLOSE_RANGE_CLOEXEC != 0 {
            c.process.files.set_cloexec(fd, true)
        } else {
            close(c, fd).map(|_| ())
        };
        if fd >= c.process.files.capacity() {
            break;
        }
    }
    Ok(0)
}

pub fn dup(c: &Caller, fd: usize, min: usize, cloexec: bool) -> SysResult {
    let file = c.process.files.get(fd)?;
    c.process.files.install(file, cloexec, min)
}

pub fn dup2(c: &Caller, old: usize, new: usize) -> SysResult {
    if old == new {
        // Valid descriptor: nothing to do. Otherwise EBADF.
        c.process.files.get(old)?;
        return Ok(new);
    }
    forget_locks(c, new);
    c.process.files.replace(old, new, false)
}

pub fn dup3(c: &Caller, old: usize, new: usize, flags: usize) -> SysResult {
    if old == new || flags & !(O_CLOEXEC as usize) != 0 {
        return Err(Errno::EINVAL);
    }
    forget_locks(c, new);
    c.process
        .files
        .replace(old, new, flags & O_CLOEXEC as usize != 0)
}

pub fn fcntl(c: &Caller, fd: usize, cmd: usize, arg: usize) -> SysResult {
    const F_DUPFD: usize = 0;
    const F_GETFD: usize = 1;
    const F_SETFD: usize = 2;
    const F_GETFL: usize = 3;
    const F_SETFL: usize = 4;
    const F_DUPFD_CLOEXEC: usize = 1030;
    const F_SETPIPE_SZ: usize = 1031;
    const F_GETPIPE_SZ: usize = 1032;
    const FD_CLOEXEC: usize = 1;
    const O_ASYNC: usize = 0o20000;
    // Linux reports files opened on a 64-bit kernel as O_LARGEFILE.
    #[cfg(target_arch = "x86_64")]
    const O_LARGEFILE: u32 = 0o100000;
    #[cfg(any(target_arch = "aarch64", target_family = "wasm"))]
    const O_LARGEFILE: u32 = 0o400000;
    let files = &c.process.files;
    match cmd {
        F_DUPFD => dup(c, fd, arg, false),
        F_DUPFD_CLOEXEC => dup(c, fd, arg, true),
        F_GETFD => files.cloexec(fd).map(|on| if on { FD_CLOEXEC } else { 0 }),
        F_SETFD => files.set_cloexec(fd, arg & FD_CLOEXEC != 0).map(|()| 0),
        F_GETFL => files.get(fd).map(|f| (f.flags() | O_LARGEFILE) as usize),
        F_SETFL => {
            let file = files.get(fd)?;
            // Of a pipe it would ask for packets, and of a device nothing.
            if arg as u32 & fs::O_DIRECT != 0 && !file.file.seekable() {
                return Err(Errno::EINVAL);
            }
            // Nobody sends a signal when it is ready.
            if arg & O_ASYNC != 0 {
                return Err(Errno::EINVAL);
            }
            file.set_status_flags(arg as u32);
            Ok(0)
        }
        F_GETLK | F_SETLK | F_SETLKW | F_OFD_GETLK | F_OFD_SETLK | F_OFD_SETLKW => {
            record_lock(c, fd, cmd, arg)
        }
        F_GETPIPE_SZ | F_SETPIPE_SZ => {
            let file = files.get(fd)?;
            let any = file.file.as_any();
            if any.is::<pipe::Reader>() || any.is::<pipe::Writer>() {
                Ok(pipe::CAPACITY)
            } else {
                Err(Errno::EBADF)
            }
        }
        _ => {
            files.get(fd)?;
            Err(Errno::EINVAL)
        }
    }
}

pub fn ioctl(c: &Caller, fd: usize, cmd: usize, arg: usize) -> SysResult {
    const FIONCLEX: usize = 0x5450;
    const FIOCLEX: usize = 0x5451;
    const FIONBIO: usize = 0x5421;
    let file = c.process.files.get(fd)?;
    match cmd {
        FIOCLEX => c.process.files.set_cloexec(fd, true).map(|()| 0),
        FIONCLEX => c.process.files.set_cloexec(fd, false).map(|()| 0),
        FIONBIO => {
            let on = uaccess::read_u32(arg)? != 0;
            file.set_status_flags((file.flags() & !O_NONBLOCK) | if on { O_NONBLOCK } else { 0 });
            Ok(0)
        }
        _ => file.file.ioctl(cmd, arg),
    }
}

pub fn pipe(c: &Caller, fds: usize, flags: usize) -> SysResult {
    let flags = flags as u32;
    if flags & !(O_CLOEXEC | O_NONBLOCK) != 0 {
        return Err(Errno::EINVAL);
    }
    let (reader, writer) = pipe::new();
    let cloexec = flags & O_CLOEXEC != 0;
    let status = flags & O_NONBLOCK;
    let files = &c.process.files;
    let r = files.install(OpenFile::new(reader, status), cloexec, 0)?;
    let w = match files.install(OpenFile::new(writer, status | O_WRONLY), cloexec, 0) {
        Ok(w) => w,
        Err(e) => {
            let _ = files.close(r);
            return Err(e);
        }
    };
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&(r as u32).to_le_bytes());
    out[4..].copy_from_slice(&(w as u32).to_le_bytes());
    if let Err(e) = uaccess::write(fds, &out) {
        // Nothing may stay open that the program never learned about.
        let _ = files.close(r);
        let _ = files.close(w);
        return Err(e);
    }
    Ok(0)
}

/// `signalfd4` and, without flags, `signalfd`: a descriptor that reads
/// the signals of the set at `mask`, or a new set for the one `fd` is.
pub fn signalfd(c: &Caller, fd: usize, mask: usize, size: usize, flags: usize) -> SysResult {
    let flags = flags as u32;
    if flags & !(O_CLOEXEC | O_NONBLOCK) != 0 || size != 8 {
        return Err(Errno::EINVAL);
    }
    let mask = crate::uaccess::read_u64(mask)?;
    if fd as i32 != -1 {
        let file = c.process.files.get(fd)?;
        let existing = file
            .file
            .as_any()
            .downcast_ref::<crate::fs::signalfd::SignalFd>()
            .ok_or(Errno::EINVAL)?;
        existing.set_mask(mask);
        return Ok(fd);
    }
    c.process.files.install(
        OpenFile::new(crate::fs::signalfd::SignalFd::new(mask), flags & O_NONBLOCK),
        flags & O_CLOEXEC != 0,
        0,
    )
}

pub fn eventfd(c: &Caller, initial: usize, flags: usize) -> SysResult {
    let flags = flags as u32;
    if flags & !(O_CLOEXEC | O_NONBLOCK | eventfd::EFD_SEMAPHORE) != 0 {
        return Err(Errno::EINVAL);
    }
    let file = Arc::new(eventfd::EventFd::new(
        initial as u32 as u64,
        flags & eventfd::EFD_SEMAPHORE != 0,
    ));
    c.process.files.install(
        OpenFile::new(file, (flags & O_NONBLOCK) | O_RDWR),
        flags & O_CLOEXEC != 0,
        0,
    )
}

/// `inotify_init1`: an instance with no watches.
pub fn inotify_init(c: &Caller, flags: usize) -> SysResult {
    let flags = flags as u32;
    if flags & !(O_CLOEXEC | O_NONBLOCK) != 0 {
        return Err(Errno::EINVAL);
    }
    c.process.files.install(
        OpenFile::new(Arc::new(fs::inotify::Inotify::new()), flags & O_NONBLOCK),
        flags & O_CLOEXEC != 0,
        0,
    )
}

/// `sendfile`: bytes of a file with positions go to another file, a
/// socket most often, without passing through the program. A piece at a
/// time through a buffer of the kernel; what was sent is counted even if
/// a later piece fails, as on Linux.
pub fn sendfile(c: &Caller, out_fd: usize, in_fd: usize, offset: usize, count: usize) -> SysResult {
    const PIECE: usize = 64 * 1024;
    let input = c.process.files.get(in_fd)?;
    let output = c.process.files.get(out_fd)?;
    if !input.readable() || !output.writable() {
        return Err(Errno::EBADF);
    }
    if !input.file.seekable() || output.flags() & fs::O_APPEND != 0 {
        return Err(Errno::EINVAL);
    }
    let count = count.min(0x7fff_f000);
    let mut at = if offset != 0 {
        let at = uaccess::read_u64(offset)?;
        if (at as i64) < 0 {
            return Err(Errno::EINVAL);
        }
        at
    } else {
        *input.pos.lock()
    };
    let mut sent = 0;
    let mut failed = None;
    while sent < count {
        let mut sink = UserIo::kernel(alloc::vec![0; (count - sent).min(PIECE)]);
        let read = match input.file.read_at(&mut sink, at) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                failed = Some(e);
                break;
            }
        };
        let mut data = sink.into_kernel();
        data.truncate(read);
        match output.write(&mut UserIo::kernel(data)) {
            Ok(n) => {
                sent += n;
                at += n as u64;
                if n < read {
                    break;
                }
            }
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
    }
    if offset != 0 {
        uaccess::write_u64(offset, at)?;
    } else {
        *input.pos.lock() = at;
    }
    match failed {
        Some(e) if sent == 0 => Err(e),
        _ => Ok(sent),
    }
}
