//! Sockets.

use core::sync::atomic::Ordering;

use jk_core::abi::errno::Errno;
use jk_core::net::wire::Ip4;

use super::{Caller, SysResult};
use crate::fs::{O_CLOEXEC, O_NONBLOCK, O_RDWR, OpenFile};
use crate::net::socket::{MSG_TRUNC, Proto, Socket};
use crate::net::tcp::TcpSock;
use crate::net::udp::UdpSock;
use crate::net::{ANY, LOCALHOST};
use crate::uaccess::{self, UserIo};

const AF_UNSPEC: u16 = 0;
const AF_INET: u16 = 2;
const AF_INET6: u16 = 10;
const SOCK_STREAM: usize = 1;
const SOCK_DGRAM: usize = 2;
const IN_LEN: usize = 16;
const IN6_LEN: usize = 28;
/// `struct msghdr`.
const MSGHDR: usize = 56;
/// `struct mmsghdr`: a `msghdr` and the bytes moved.
const MMSGHDR: usize = 64;
const MMSG_MAX: usize = 1024;

type Addr = (Ip4, u16);

pub fn socket(c: &Caller, domain: usize, kind: usize, protocol: usize) -> SysResult {
    let v6 = match domain as u16 {
        AF_INET => false,
        AF_INET6 => true,
        _ => return Err(Errno::EAFNOSUPPORT),
    };
    let flags = kind as u32 & (O_NONBLOCK | O_CLOEXEC);
    let proto = match (kind & 0xf, protocol) {
        (SOCK_STREAM, 0 | 6) => Proto::Tcp(TcpSock::new()),
        (SOCK_DGRAM, 0 | 17) => Proto::Udp(UdpSock::new()),
        (SOCK_STREAM | SOCK_DGRAM, _) => return Err(Errno::EPROTONOSUPPORT),
        _ => return Err(Errno::EPROTONOSUPPORT),
    };
    c.process.files.install(
        OpenFile::new(Socket::new(v6, proto), (flags & O_NONBLOCK) | O_RDWR),
        flags & O_CLOEXEC != 0,
        0,
    )
}

/// Reads a socket address. `Ok(None)` for `AF_UNSPEC`.
fn read_addr(addr: usize, len: usize) -> Result<Option<Addr>, Errno> {
    if len < 2 {
        return Err(Errno::EINVAL);
    }
    let family = u16::from_le_bytes(uaccess::read::<2>(addr)?);
    match family {
        AF_UNSPEC => Ok(None),
        AF_INET => {
            if len < IN_LEN {
                return Err(Errno::EINVAL);
            }
            let raw = uaccess::read::<8>(addr)?;
            Ok(Some((
                [raw[4], raw[5], raw[6], raw[7]],
                u16::from_be_bytes([raw[2], raw[3]]),
            )))
        }
        AF_INET6 => {
            if len < IN6_LEN {
                return Err(Errno::EINVAL);
            }
            let raw = uaccess::read::<24>(addr)?;
            let port = u16::from_be_bytes([raw[2], raw[3]]);
            let a = &raw[8..24];
            let ip = if a.iter().all(|b| *b == 0) {
                ANY
            } else if a[..15].iter().all(|b| *b == 0) && a[15] == 1 {
                LOCALHOST
            } else if a[..10].iter().all(|b| *b == 0) && a[10] == 0xff && a[11] == 0xff {
                [a[12], a[13], a[14], a[15]]
            } else {
                // A real IPv6 address: there is no way to it.
                return Err(Errno::ENETUNREACH);
            };
            Ok(Some((ip, port)))
        }
        _ => Err(Errno::EAFNOSUPPORT),
    }
}

/// Writes a socket address where the application asked, with the length
/// it really has: as much of it as fits.
fn write_addr(v6: bool, from: Addr, addr: usize, len_ptr: usize) -> Result<(), Errno> {
    if addr == 0 || len_ptr == 0 {
        return Ok(());
    }
    let room = uaccess::read_u32(len_ptr)? as usize;
    let mut raw = [0u8; IN6_LEN];
    let len = if v6 {
        raw[..2].copy_from_slice(&AF_INET6.to_le_bytes());
        raw[2..4].copy_from_slice(&from.1.to_be_bytes());
        if from.0 != ANY {
            raw[18] = 0xff;
            raw[19] = 0xff;
            raw[20..24].copy_from_slice(&from.0);
        }
        IN6_LEN
    } else {
        raw[..2].copy_from_slice(&AF_INET.to_le_bytes());
        raw[2..4].copy_from_slice(&from.1.to_be_bytes());
        raw[4..8].copy_from_slice(&from.0);
        IN_LEN
    };
    uaccess::write(addr, &raw[..len.min(room)])?;
    uaccess::write_u32(len_ptr, len as u32)
}

/// Runs `f` on the socket behind `fd`.
fn with_socket<T>(
    c: &Caller,
    fd: usize,
    f: impl FnOnce(&OpenFile, &Socket) -> Result<T, Errno>,
) -> Result<T, Errno> {
    let file = c.process.files.get(fd)?;
    let socket = file
        .file
        .as_any()
        .downcast_ref::<Socket>()
        .ok_or(Errno::ENOTSOCK)?;
    f(&file, socket)
}

pub fn bind(c: &Caller, fd: usize, addr: usize, len: usize) -> SysResult {
    with_socket(c, fd, |_, s| {
        let (ip, port) = read_addr(addr, len)
            .map_err(|e| {
                if e == Errno::ENETUNREACH {
                    Errno::EADDRNOTAVAIL
                } else {
                    e
                }
            })?
            .ok_or(Errno::EAFNOSUPPORT)?;
        match &s.proto {
            Proto::Tcp(t) => t.bind(ip, port)?,
            Proto::Udp(u) => u.bind(ip, port)?,
        }
        Ok(0)
    })
}

pub fn listen(c: &Caller, fd: usize, backlog: usize) -> SysResult {
    with_socket(c, fd, |_, s| {
        s.tcp()
            .ok_or(Errno::EOPNOTSUPP)?
            .listen(backlog as i32 as isize as usize)?;
        Ok(0)
    })
}

pub fn accept(c: &Caller, fd: usize, addr: usize, len_ptr: usize, flags: usize) -> SysResult {
    let flags = flags as u32;
    if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 {
        return Err(Errno::EINVAL);
    }
    with_socket(c, fd, |file, s| {
        let listener = s.tcp().ok_or(Errno::EOPNOTSUPP)?;
        let child = listener.accept(file.nonblocking())?;
        let peer = child.remote().unwrap_or((ANY, 0));
        let socket = Socket::new(s.v6, Proto::Tcp(child));
        let new = c.process.files.install(
            OpenFile::new(socket, (flags & O_NONBLOCK) | O_RDWR),
            flags & O_CLOEXEC != 0,
            0,
        )?;
        if let Err(e) = write_addr(s.v6, peer, addr, len_ptr) {
            let _ = c.process.files.close(new);
            return Err(e);
        }
        Ok(new)
    })
}

pub fn connect(c: &Caller, fd: usize, addr: usize, len: usize) -> SysResult {
    with_socket(c, fd, |file, s| {
        let to = read_addr(addr, len)?;
        match (&s.proto, to) {
            (Proto::Tcp(t), Some((ip, port))) => t.connect(ip, port, file.nonblocking())?,
            (Proto::Udp(u), Some((ip, port))) => u.connect(ip, port)?,
            (Proto::Udp(u), None) => u.disconnect(),
            (Proto::Tcp(_), None) => return Err(Errno::EAFNOSUPPORT),
        }
        Ok(0)
    })
}

pub fn getsockname(c: &Caller, fd: usize, addr: usize, len_ptr: usize) -> SysResult {
    with_socket(c, fd, |_, s| {
        let local = match &s.proto {
            Proto::Tcp(t) => t.local(),
            Proto::Udp(u) => u.local(),
        };
        write_addr(s.v6, local, addr, len_ptr).map(|()| 0)
    })
}

pub fn getpeername(c: &Caller, fd: usize, addr: usize, len_ptr: usize) -> SysResult {
    with_socket(c, fd, |_, s| {
        let peer = match &s.proto {
            Proto::Tcp(t) => t.remote(),
            Proto::Udp(u) => u.remote(),
        }
        .ok_or(Errno::ENOTCONN)?;
        write_addr(s.v6, peer, addr, len_ptr).map(|()| 0)
    })
}

pub fn sendto(
    c: &Caller,
    fd: usize,
    mut io: UserIo,
    flags: usize,
    addr: usize,
    len: usize,
) -> SysResult {
    with_socket(c, fd, |file, s| {
        let to = if addr != 0 {
            read_addr(addr, len)?
        } else {
            None
        };
        s.send(&mut io, to, file.nonblocking(), flags as u32)
    })
}

pub fn recvfrom(
    c: &Caller,
    fd: usize,
    mut io: UserIo,
    flags: usize,
    addr: usize,
    len_ptr: usize,
) -> SysResult {
    with_socket(c, fd, |file, s| {
        let flags = flags as u32;
        let read = s.recv(&mut io, file.nonblocking(), flags)?;
        if let Some(from) = read.from {
            write_addr(s.v6, from, addr, len_ptr)?;
        }
        Ok(if flags & MSG_TRUNC != 0 {
            read.len
        } else {
            read.copied
        })
    })
}

/// One message of `sendmsg`: returns the bytes sent.
fn send_one(file: &OpenFile, s: &Socket, msg: usize, flags: u32) -> SysResult {
    let raw = uaccess::read::<MSGHDR>(msg)?;
    let name = uaccess::get_u64(&raw, 0) as usize;
    let name_len = uaccess::get_u32(&raw, 8) as usize;
    let iov = uaccess::get_u64(&raw, 16) as usize;
    let iov_len = uaccess::get_u64(&raw, 24) as usize;
    let to = if name != 0 {
        read_addr(name, name_len)?
    } else {
        None
    };
    let mut io = UserIo::iovec(iov, iov_len)?;
    s.send(&mut io, to, file.nonblocking(), flags)
}

/// One message of `recvmsg`: returns the bytes received.
fn recv_one(file: &OpenFile, s: &Socket, msg: usize, flags: u32) -> SysResult {
    let raw = uaccess::read::<MSGHDR>(msg)?;
    let name = uaccess::get_u64(&raw, 0) as usize;
    let iov = uaccess::get_u64(&raw, 16) as usize;
    let iov_len = uaccess::get_u64(&raw, 24) as usize;
    let mut io = UserIo::iovec(iov, iov_len)?;
    let read = s.recv(&mut io, file.nonblocking(), flags)?;
    match read.from {
        // The length of the name is a field of the message itself.
        Some(from) if name != 0 => write_addr(s.v6, from, name, msg + 8)?,
        _ => uaccess::write_u32(msg + 8, 0)?,
    }
    // No ancillary data is ever delivered.
    uaccess::write_u64(msg + 40, 0)?;
    uaccess::write_u32(msg + 48, if read.truncated { MSG_TRUNC } else { 0 })?;
    Ok(if flags & MSG_TRUNC != 0 {
        read.len
    } else {
        read.copied
    })
}

pub fn sendmsg(c: &Caller, fd: usize, msg: usize, flags: usize) -> SysResult {
    with_socket(c, fd, |file, s| send_one(file, s, msg, flags as u32))
}

pub fn recvmsg(c: &Caller, fd: usize, msg: usize, flags: usize) -> SysResult {
    with_socket(c, fd, |file, s| recv_one(file, s, msg, flags as u32))
}

/// `sendmmsg` and `recvmmsg`: one message after another until one cannot
/// be moved; an error after the first is not reported, as on Linux.
fn many(
    c: &Caller,
    fd: usize,
    vec: usize,
    count: usize,
    flags: usize,
    one: fn(&OpenFile, &Socket, usize, u32) -> SysResult,
) -> SysResult {
    with_socket(c, fd, |file, s| {
        let mut done = 0;
        for i in 0..count.min(MMSG_MAX) {
            let msg = vec + i * MMSGHDR;
            match one(file, s, msg, flags as u32) {
                Ok(n) => uaccess::write_u32(msg + MSGHDR, n as u32)?,
                Err(e) if done == 0 => return Err(e),
                Err(_) => break,
            }
            done += 1;
        }
        Ok(done)
    })
}

pub fn sendmmsg(c: &Caller, fd: usize, vec: usize, count: usize, flags: usize) -> SysResult {
    many(c, fd, vec, count, flags, send_one)
}

pub fn recvmmsg(c: &Caller, fd: usize, vec: usize, count: usize, flags: usize) -> SysResult {
    // After the first message the rest are taken only if they are there.
    many(c, fd, vec, count, flags, |file, s, msg, flags| {
        recv_one(file, s, msg, flags)
    })
}

pub fn shutdown(c: &Caller, fd: usize, how: usize) -> SysResult {
    with_socket(c, fd, |_, s| {
        let (read, write) = match how {
            0 => (true, false),
            1 => (false, true),
            2 => (true, true),
            _ => return Err(Errno::EINVAL),
        };
        match &s.proto {
            Proto::Tcp(t) => t.shutdown(read, write)?,
            Proto::Udp(u) => u.shutdown(read),
        }
        Ok(0)
    })
}

const SOL_SOCKET: usize = 1;
const IPPROTO_IP: usize = 0;
const IPPROTO_TCP: usize = 6;
const IPPROTO_IPV6: usize = 41;

const SO_REUSEADDR: usize = 2;
const SO_TYPE: usize = 3;
const SO_ERROR: usize = 4;
const SO_BROADCAST: usize = 6;
const SO_SNDBUF: usize = 7;
const SO_RCVBUF: usize = 8;
const SO_KEEPALIVE: usize = 9;
const SO_LINGER: usize = 13;
const SO_REUSEPORT: usize = 15;
const SO_RCVTIMEO: usize = 20;
const SO_SNDTIMEO: usize = 21;
const SO_ACCEPTCONN: usize = 30;
const SO_PROTOCOL: usize = 38;
const SO_DOMAIN: usize = 39;

const TCP_NODELAY: usize = 1;
const TCP_MAXSEG: usize = 2;
const TCP_CORK: usize = 3;
const TCP_KEEPIDLE: usize = 4;
const TCP_KEEPINTVL: usize = 5;
const TCP_KEEPCNT: usize = 6;
const TCP_INFO: usize = 11;

fn read_timeval(addr: usize, len: usize) -> Result<u64, Errno> {
    if len < 16 {
        return Err(Errno::EINVAL);
    }
    let raw = uaccess::read::<16>(addr)?;
    let (sec, usec) = (uaccess::get_u64(&raw, 0), uaccess::get_u64(&raw, 8));
    if sec > i64::MAX as u64 / 2_000_000_000 || usec >= 1_000_000 {
        return Err(Errno::EDOM);
    }
    Ok(sec * 1_000_000_000 + usec * 1000)
}

pub fn setsockopt(
    c: &Caller,
    fd: usize,
    level: usize,
    name: usize,
    value: usize,
    len: usize,
) -> SysResult {
    with_socket(c, fd, |_, s| {
        let int = || -> Result<i32, Errno> {
            if len < 4 {
                return Err(Errno::EINVAL);
            }
            Ok(uaccess::read_u32(value)? as i32)
        };
        match (level, name, &s.proto) {
            (SOL_SOCKET, SO_RCVTIMEO, _) => {
                s.rcv_timeout
                    .store(read_timeval(value, len)?, Ordering::Relaxed);
            }
            (SOL_SOCKET, SO_SNDTIMEO, _) => {
                s.snd_timeout
                    .store(read_timeval(value, len)?, Ordering::Relaxed);
            }
            (SOL_SOCKET, SO_REUSEADDR | SO_REUSEPORT, Proto::Tcp(t)) => {
                let on = int()? != 0;
                t.set_options(|o| o.reuse = on);
            }
            (SOL_SOCKET, SO_KEEPALIVE, Proto::Tcp(t)) => {
                let on = int()? != 0;
                t.set_options(|o| o.keepalive = on);
            }
            (SOL_SOCKET, SO_SNDBUF, Proto::Tcp(t)) => {
                let n = int()?.max(0) as usize;
                t.set_options(|o| o.snd_buf = n);
            }
            (SOL_SOCKET, SO_RCVBUF, Proto::Tcp(t)) => {
                let n = int()?.max(0) as usize;
                t.set_options(|o| o.rcv_buf = n);
            }
            (SOL_SOCKET, SO_RCVBUF, Proto::Udp(u)) => u.set_rcv_buf(int()?.max(0) as usize),
            (SOL_SOCKET, SO_LINGER, Proto::Tcp(t)) => {
                if len < 8 {
                    return Err(Errno::EINVAL);
                }
                let raw = uaccess::read::<8>(value)?;
                let on = uaccess::get_u32(&raw, 0) != 0;
                let secs = uaccess::get_u32(&raw, 4);
                t.set_options(|o| o.linger = on.then_some(secs));
            }
            // Accepted: what they ask for is how this kernel behaves, or
            // changes nothing an application in a VM can observe.
            (
                SOL_SOCKET,
                SO_REUSEADDR | SO_REUSEPORT | SO_BROADCAST | SO_KEEPALIVE | SO_SNDBUF | SO_LINGER,
                _,
            ) => {
                int().or_else(|e| if name == SO_LINGER { Ok(0) } else { Err(e) })?;
            }
            (IPPROTO_TCP, TCP_NODELAY, Proto::Tcp(t)) => {
                let on = int()? != 0;
                t.set_options(|o| o.nodelay = on);
            }
            (IPPROTO_TCP, TCP_CORK, Proto::Tcp(t)) => {
                // Corked is what a socket is without TCP_NODELAY.
                let on = int()? != 0;
                if on {
                    t.set_options(|o| o.nodelay = false);
                }
            }
            (IPPROTO_TCP, TCP_KEEPIDLE, Proto::Tcp(t)) => {
                let n = int()?;
                if !(1..=32767).contains(&n) {
                    return Err(Errno::EINVAL);
                }
                t.set_options(|o| o.keep_idle = n as u64);
            }
            (IPPROTO_TCP, TCP_KEEPINTVL, Proto::Tcp(t)) => {
                let n = int()?;
                if !(1..=32767).contains(&n) {
                    return Err(Errno::EINVAL);
                }
                t.set_options(|o| o.keep_interval = n as u64);
            }
            (IPPROTO_TCP, TCP_KEEPCNT, Proto::Tcp(t)) => {
                let n = int()?;
                if !(1..=127).contains(&n) {
                    return Err(Errno::EINVAL);
                }
                t.set_options(|o| o.keep_count = n as u32);
            }
            (IPPROTO_TCP, _, Proto::Tcp(_)) | (IPPROTO_IP | IPPROTO_IPV6, _, _) => {}
            _ => return Err(Errno::ENOPROTOOPT),
        }
        Ok(0)
    })
}

pub fn getsockopt(
    c: &Caller,
    fd: usize,
    level: usize,
    name: usize,
    value: usize,
    len_ptr: usize,
) -> SysResult {
    with_socket(c, fd, |_, s| {
        let room = uaccess::read_u32(len_ptr)? as usize;
        let mut out = [0u8; 16];
        let mut len = 4;
        let mut int = |v: i32| out[..4].copy_from_slice(&v.to_le_bytes());
        let opts = s.tcp().map(|t| t.options());
        match (level, name) {
            (SOL_SOCKET, SO_TYPE) => int(match &s.proto {
                Proto::Tcp(_) => SOCK_STREAM as i32,
                Proto::Udp(_) => SOCK_DGRAM as i32,
            }),
            (SOL_SOCKET, SO_DOMAIN) => int(i32::from(if s.v6 { AF_INET6 } else { AF_INET })),
            (SOL_SOCKET, SO_PROTOCOL) => int(match &s.proto {
                Proto::Tcp(_) => 6,
                Proto::Udp(_) => 17,
            }),
            (SOL_SOCKET, SO_ERROR) => {
                int(s.tcp().and_then(|t| t.take_error()).map_or(0, |e| e.0));
            }
            (SOL_SOCKET, SO_ACCEPTCONN) => {
                int(i32::from(s.tcp().is_some_and(|t| t.is_listening())))
            }
            (SOL_SOCKET, SO_REUSEADDR | SO_REUSEPORT) => {
                int(i32::from(opts.is_some_and(|o| o.reuse)))
            }
            (SOL_SOCKET, SO_KEEPALIVE) => int(i32::from(opts.is_some_and(|o| o.keepalive))),
            (SOL_SOCKET, SO_SNDBUF) => int(opts.map_or(212_992, |o| o.snd_buf as i32)),
            (SOL_SOCKET, SO_RCVBUF) => int(match &s.proto {
                Proto::Tcp(t) => t.options().rcv_buf as i32,
                Proto::Udp(u) => u.rcv_buf() as i32,
            }),
            (SOL_SOCKET, SO_BROADCAST) => int(0),
            (SOL_SOCKET, SO_LINGER) => {
                let linger = opts.and_then(|o| o.linger);
                out[..4].copy_from_slice(&u32::from(linger.is_some()).to_le_bytes());
                out[4..8].copy_from_slice(&linger.unwrap_or(0).to_le_bytes());
                len = 8;
            }
            (SOL_SOCKET, SO_RCVTIMEO | SO_SNDTIMEO) => {
                let ns = if name == SO_RCVTIMEO {
                    &s.rcv_timeout
                } else {
                    &s.snd_timeout
                }
                .load(Ordering::Relaxed);
                out[..8].copy_from_slice(&(ns / 1_000_000_000).to_le_bytes());
                out[8..].copy_from_slice(&(ns % 1_000_000_000 / 1000).to_le_bytes());
                len = 16;
            }
            (IPPROTO_TCP, TCP_NODELAY) => int(i32::from(opts.ok_or(Errno::ENOPROTOOPT)?.nodelay)),
            (IPPROTO_TCP, TCP_MAXSEG) => int(s.tcp().ok_or(Errno::ENOPROTOOPT)?.mss() as i32),
            (IPPROTO_TCP, TCP_KEEPIDLE) => int(opts.ok_or(Errno::ENOPROTOOPT)?.keep_idle as i32),
            (IPPROTO_TCP, TCP_KEEPINTVL) => {
                int(opts.ok_or(Errno::ENOPROTOOPT)?.keep_interval as i32)
            }
            (IPPROTO_TCP, TCP_KEEPCNT) => int(opts.ok_or(Errno::ENOPROTOOPT)?.keep_count as i32),
            // `struct tcp_info` is not kept: who asks gets "no such option"
            // and falls back, which beats numbers that mean nothing.
            (IPPROTO_TCP, TCP_INFO) => return Err(Errno::ENOPROTOOPT),
            (IPPROTO_TCP, _) if s.tcp().is_some() => int(0),
            (IPPROTO_IP | IPPROTO_IPV6, _) => int(0),
            _ => return Err(Errno::ENOPROTOOPT),
        }
        let len = len.min(room);
        uaccess::write(value, &out[..len])?;
        uaccess::write_u32(len_ptr, len as u32)?;
        Ok(0)
    })
}
