//! Descriptors and the few names that exist before there is a file system.

use alloc::sync::Arc;

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::{S_IFDIR, STAT_MAX, STATX_SIZE, Stat};

use super::{Caller, SysResult};
use crate::arch;
use crate::fs::{
    self, File, O_ACCMODE, O_CLOEXEC, O_NONBLOCK, O_RDWR, O_WRONLY, OpenFile, devices, eventfd,
    pipe,
};
use crate::uaccess::{self, UserIo};

/// Longest path a call accepts (`PATH_MAX`, including the terminator).
const PATH_MAX: usize = 4096;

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

/// `lseek`, `pread64`, `pwrite64`: nothing a descriptor can refer to has a
/// position yet.
pub fn no_position(c: &Caller, fd: usize) -> SysResult {
    c.process.files.get(fd)?;
    Err(Errno::ESPIPE)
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

/// What a path names, before there is a file system.
enum Node {
    Device(Arc<dyn File>),
    Directory,
}

fn lookup(path: &[u8]) -> Result<Node, Errno> {
    match path {
        b"" => Err(Errno::ENOENT),
        b"/dev/null" => Ok(Node::Device(Arc::new(devices::Null))),
        b"/dev/zero" => Ok(Node::Device(Arc::new(devices::Zero))),
        b"/dev/urandom" | b"/dev/random" => Ok(Node::Device(Arc::new(devices::Random))),
        b"/" | b"/dev" | b"/dev/" | b"." | b"/." => Ok(Node::Directory),
        _ => Err(Errno::ENOENT),
    }
}

fn directory_stat() -> Stat {
    Stat {
        ino: 1,
        mode: S_IFDIR | 0o755,
        nlink: 2,
        blksize: 4096,
        ..Stat::default()
    }
}

fn stat_of(node: &Node) -> Stat {
    match node {
        Node::Device(file) => file.stat(),
        Node::Directory => directory_stat(),
    }
}

/// `open` and `openat`: the directory descriptor does not matter while
/// every name that exists is absolute.
pub fn open(c: &Caller, path: usize, flags: usize) -> SysResult {
    let path = uaccess::read_cstr(path, PATH_MAX - 1)?;
    let flags = flags as u32;
    match lookup(&path)? {
        Node::Device(file) => {
            if flags & fs::O_DIRECTORY != 0 {
                return Err(Errno::ENOTDIR);
            }
            c.process.files.install(
                OpenFile::new(file, flags & (O_ACCMODE | O_NONBLOCK | fs::O_APPEND)),
                flags & O_CLOEXEC != 0,
                0,
            )
        }
        // Directories cannot be listed yet.
        Node::Directory if flags & O_ACCMODE != 0 => Err(Errno::EISDIR),
        Node::Directory => Err(Errno::EACCES),
    }
}

fn write_stat(addr: usize, stat: &Stat) -> SysResult {
    let mut out = [0u8; STAT_MAX];
    let n = stat.encode(arch::ARCH, &mut out);
    uaccess::write(addr, &out[..n])?;
    Ok(0)
}

pub fn stat_path(path: usize, buf: usize) -> SysResult {
    let path = uaccess::read_cstr(path, PATH_MAX - 1)?;
    write_stat(buf, &stat_of(&lookup(&path)?))
}

pub fn fstat(c: &Caller, fd: usize, buf: usize) -> SysResult {
    write_stat(buf, &c.process.files.get(fd)?.file.stat())
}

const AT_EMPTY_PATH: usize = 0x1000;

/// The metadata `(dirfd, path, flags)` names.
fn stat_at(c: &Caller, dirfd: usize, path: usize, flags: usize) -> Result<Stat, Errno> {
    let path = uaccess::read_cstr(path, PATH_MAX - 1)?;
    if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        return Ok(c.process.files.get(dirfd)?.file.stat());
    }
    Ok(stat_of(&lookup(&path)?))
}

pub fn fstatat(c: &Caller, dirfd: usize, path: usize, buf: usize, flags: usize) -> SysResult {
    write_stat(buf, &stat_at(c, dirfd, path, flags)?)
}

pub fn statx(c: &Caller, dirfd: usize, path: usize, flags: usize, buf: usize) -> SysResult {
    let stat = stat_at(c, dirfd, path, flags)?;
    let mut out = [0u8; STATX_SIZE];
    stat.encode_statx(&mut out);
    uaccess::write(buf, &out)?;
    Ok(0)
}

pub fn access(path: usize) -> SysResult {
    let path = uaccess::read_cstr(path, PATH_MAX - 1)?;
    lookup(&path).map(|_| 0)
}

pub fn readlink(c: &Caller, path: usize, buf: usize, len: usize) -> SysResult {
    let path = uaccess::read_cstr(path, PATH_MAX - 1)?;
    if len == 0 {
        return Err(Errno::EINVAL);
    }
    match path.as_slice() {
        // Where a program looks for itself.
        b"/proc/self/exe" => {
            let mut target = alloc::vec![b'/'];
            target.extend_from_slice(c.process.name.trim_start_matches('/').as_bytes());
            let n = target.len().min(len);
            uaccess::write(buf, &target[..n])?;
            Ok(n)
        }
        other => lookup(other).and(Err(Errno::EINVAL)),
    }
}

pub fn getcwd(buf: usize, len: usize) -> SysResult {
    if len < 2 {
        return Err(Errno::ERANGE);
    }
    uaccess::write(buf, b"/\0")?;
    Ok(2)
}
