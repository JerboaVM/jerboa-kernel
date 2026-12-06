//! Descriptors: reading, writing, duplicating and the calls that make
//! them out of nothing.

use alloc::sync::Arc;

use jk_core::abi::errno::Errno;

use super::{Caller, SysResult};
use crate::fs::{self, O_CLOEXEC, O_NONBLOCK, O_RDWR, O_WRONLY, OpenFile, eventfd, pipe};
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
            c.process.files.close(fd)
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
    c.process.files.replace(old, new, false)
}

pub fn dup3(c: &Caller, old: usize, new: usize, flags: usize) -> SysResult {
    if old == new || flags & !(O_CLOEXEC as usize) != 0 {
        return Err(Errno::EINVAL);
    }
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
    // Linux reports files opened on a 64-bit kernel as O_LARGEFILE.
    #[cfg(target_arch = "x86_64")]
    const O_LARGEFILE: u32 = 0o100000;
    #[cfg(target_arch = "aarch64")]
    const O_LARGEFILE: u32 = 0o400000;
    let files = &c.process.files;
    match cmd {
        F_DUPFD => dup(c, fd, arg, false),
        F_DUPFD_CLOEXEC => dup(c, fd, arg, true),
        F_GETFD => files.cloexec(fd).map(|on| if on { FD_CLOEXEC } else { 0 }),
        F_SETFD => files.set_cloexec(fd, arg & FD_CLOEXEC != 0).map(|()| 0),
        F_GETFL => files.get(fd).map(|f| (f.flags() | O_LARGEFILE) as usize),
        F_SETFL => {
            files.get(fd)?.set_status_flags(arg as u32);
            Ok(0)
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
