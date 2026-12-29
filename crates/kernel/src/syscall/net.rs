//! Sockets.

use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use jk_core::abi::errno::Errno;
use jk_core::net::wire::Ip4;
use jk_hal::time::now_ns;

use super::{Caller, SysResult};
use crate::fs::{O_CLOEXEC, O_NONBLOCK, O_RDWR, OpenFile};
use crate::net::netlink::NetlinkSock;
use crate::net::socket::{
    MSG_CTRUNC, MSG_DONTWAIT, MSG_ERRQUEUE, MSG_OOB, MSG_TRUNC, MSG_WAITFORONE, Proto, Socket,
    TELL_PKTINFO, TELL_PKTINFO6, TELL_TOS, TELL_TTL,
};
use crate::net::tcp::TcpSock;
use crate::net::udp::{Came, Going, UdpSock};
use crate::net::unix::{Kind, Name, UnixSock};
use crate::net::{ANY, LOCALHOST};
use crate::uaccess::{self, UserIo};

use super::sockopt::{
    IP_PKTINFO, IP_TOS, IP_TTL, IPPROTO_IP, IPPROTO_IPV6, IPV6_PKTINFO, SOL_SOCKET, SOL_UDP,
};

const AF_UNSPEC: u16 = 0;
pub(super) const AF_UNIX: u16 = 1;
pub(super) const AF_INET: u16 = 2;
pub(super) const AF_INET6: u16 = 10;
pub(super) const AF_NETLINK: u16 = 16;
pub(super) const SOCK_RAW: usize = 3;
/// `struct sockaddr_nl`: family, padding, port, groups.
const NL_LEN: usize = 12;
pub(super) const SOCK_STREAM: usize = 1;
pub(super) const SOCK_DGRAM: usize = 2;
pub(super) const SOCK_SEQPACKET: usize = 5;
/// The room for a name in `struct sockaddr_un`.
const UN_PATH: usize = 108;
const IN_LEN: usize = 16;
const IN6_LEN: usize = 28;
/// `struct msghdr`.
const MSGHDR: usize = 56;
/// `struct mmsghdr`: a `msghdr` and the bytes moved.
const MMSGHDR: usize = 64;
const MMSG_MAX: usize = 1024;

type Addr = (Ip4, u16);

fn unix_kind(kind: usize, protocol: usize) -> Result<Kind, Errno> {
    if protocol != 0 && protocol != usize::from(AF_UNIX) {
        return Err(Errno::EPROTONOSUPPORT);
    }
    match kind & 0xf {
        SOCK_STREAM => Ok(Kind::Stream),
        SOCK_DGRAM => Ok(Kind::Dgram),
        SOCK_SEQPACKET => Ok(Kind::SeqPacket),
        _ => Err(Errno::ESOCKTNOSUPPORT),
    }
}

pub fn socket(c: &Caller, domain: usize, kind: usize, protocol: usize) -> SysResult {
    if domain as u16 == AF_UNIX {
        let flags = kind as u32 & (O_NONBLOCK | O_CLOEXEC);
        return c.process.files.install(
            OpenFile::new(
                UnixSock::new(unix_kind(kind, protocol)?),
                (flags & O_NONBLOCK) | O_RDWR,
            ),
            flags & O_CLOEXEC != 0,
            0,
        );
    }
    if domain as u16 == AF_NETLINK {
        // Route netlink, to read the interfaces and addresses; the other
        // families of netlink are not there.
        if !matches!(kind & 0xf, SOCK_RAW | SOCK_DGRAM) {
            return Err(Errno::ESOCKTNOSUPPORT);
        }
        if protocol != jk_core::netlink::NETLINK_ROUTE as usize {
            return Err(Errno::EPROTONOSUPPORT);
        }
        let flags = kind as u32 & (O_NONBLOCK | O_CLOEXEC);
        return c.process.files.install(
            OpenFile::new(
                alloc::sync::Arc::new(NetlinkSock::new()),
                (flags & O_NONBLOCK) | O_RDWR,
            ),
            flags & O_CLOEXEC != 0,
            0,
        );
    }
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

pub fn socketpair(
    c: &Caller,
    domain: usize,
    kind: usize,
    protocol: usize,
    fds: usize,
) -> SysResult {
    if domain as u16 != AF_UNIX {
        return Err(Errno::EOPNOTSUPP);
    }
    let flags = kind as u32 & (O_NONBLOCK | O_CLOEXEC);
    let (a, b) = UnixSock::pair(unix_kind(kind, protocol)?);
    let files = &c.process.files;
    let status = (flags & O_NONBLOCK) | O_RDWR;
    let cloexec = flags & O_CLOEXEC != 0;
    let a = files.install(OpenFile::new(a, status), cloexec, 0)?;
    let b = match files.install(OpenFile::new(b, status), cloexec, 0) {
        Ok(b) => b,
        Err(e) => {
            let _ = files.close(a);
            return Err(e);
        }
    };
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&(a as u32).to_le_bytes());
    out[4..].copy_from_slice(&(b as u32).to_le_bytes());
    if let Err(e) = uaccess::write(fds, &out) {
        // Nothing may stay open that the program never learned about.
        let _ = files.close(a);
        let _ = files.close(b);
        return Err(e);
    }
    Ok(0)
}

/// The name in a `struct sockaddr_un`: the bytes after the family, as
/// they are for an abstract name and up to the first zero for a path.
fn read_unix(addr: usize, len: usize) -> Result<Vec<u8>, Errno> {
    if !(2..=2 + UN_PATH).contains(&len) {
        return Err(Errno::EINVAL);
    }
    let mut raw = [0u8; 2 + UN_PATH];
    if UserIo::buffer(addr, len).take(&mut raw[..len])? != len {
        return Err(Errno::EFAULT);
    }
    if u16::from_le_bytes([raw[0], raw[1]]) != AF_UNIX {
        return Err(Errno::EAFNOSUPPORT);
    }
    let name = &raw[2..len];
    Ok(match name.first() {
        // No name at all: Linux would choose one, and nothing here asks.
        None => return Err(Errno::EINVAL),
        Some(0) => name.to_vec(),
        Some(_) => name.split(|b| *b == 0).next().unwrap_or(name).to_vec(),
    })
}

/// What a name written by the application finds a socket by. With
/// `create`, the file of a path is made; without, it is looked up.
fn unix_name(c: &Caller, written: &[u8], create: bool) -> Result<Name, Errno> {
    if written[0] == 0 {
        return Ok(Name::Abstract(written[1..].to_vec()));
    }
    if crate::fs::disk::root().is_none() {
        return Ok(Name::Path(written.to_vec()));
    }
    let (dev, ino) = if create {
        super::path::socket_create(c, written)?
    } else {
        super::path::socket_find(c, written)?
    };
    Ok(Name::Node(dev, ino))
}

/// Writes a Unix socket's address where the application asked: the
/// family alone for a socket without a name.
fn write_unix(from: Option<&[u8]>, addr: usize, len_ptr: usize) -> Result<(), Errno> {
    if addr == 0 || len_ptr == 0 {
        return Ok(());
    }
    let room = uaccess::read_u32(len_ptr)? as usize;
    let mut raw = [0u8; 3 + UN_PATH];
    raw[..2].copy_from_slice(&AF_UNIX.to_le_bytes());
    let len = match from {
        None => 2,
        Some(name) => {
            raw[2..2 + name.len()].copy_from_slice(name);
            // A path ends in a zero that counts; an abstract name does not.
            2 + name.len() + usize::from(name[0] != 0)
        }
    };
    uaccess::write(addr, &raw[..len.min(room)])?;
    uaccess::write_u32(len_ptr, len as u32)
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

/// A socket of either family.
#[derive(Clone, Copy)]
pub(super) enum Sock<'a> {
    Inet(&'a Socket),
    Unix(&'a UnixSock),
    Netlink(&'a NetlinkSock),
}

/// Runs `f` on the socket behind `fd`.
pub(super) fn with_socket<T>(
    c: &Caller,
    fd: usize,
    f: impl FnOnce(&OpenFile, Sock) -> Result<T, Errno>,
) -> Result<T, Errno> {
    let file = c.process.files.get(fd)?;
    let any = file.file.as_any();
    let sock = if let Some(s) = any.downcast_ref::<Socket>() {
        Sock::Inet(s)
    } else if let Some(u) = any.downcast_ref::<UnixSock>() {
        Sock::Unix(u)
    } else {
        Sock::Netlink(any.downcast_ref::<NetlinkSock>().ok_or(Errno::ENOTSOCK)?)
    };
    f(&file, sock)
}

pub fn bind(c: &Caller, fd: usize, addr: usize, len: usize) -> SysResult {
    with_socket(c, fd, |_, sock| {
        let s = match sock {
            Sock::Inet(s) => s,
            Sock::Netlink(n) => return nl_bind(c, n, addr, len),
            Sock::Unix(u) => {
                if u.is_bound() {
                    return Err(Errno::EINVAL);
                }
                let written = read_unix(addr, len)?;
                let name = unix_name(c, &written, true).map_err(|e| {
                    // A path that leads nowhere is the caller's error; a
                    // name that is taken is an address in use.
                    if e == Errno::EEXIST {
                        Errno::EADDRINUSE
                    } else {
                        e
                    }
                })?;
                u.bind(name, written)?;
                return Ok(0);
            }
        };
        let (ip, port) = read_addr(addr, len)
            .map_err(|e| {
                if e == Errno::ENETUNREACH {
                    Errno::EADDRNOTAVAIL
                } else {
                    e
                }
            })?
            .ok_or(Errno::EAFNOSUPPORT)?;
        if let (Proto::Tcp(t), true) = (&s.proto, s.v6only.load(Ordering::Relaxed)) {
            // An IPv6-only socket has no IPv4 side: an IPv4 address in
            // IPv6 clothes is refused, and a real one binds apart.
            let raw = uaccess::read::<24>(addr)?;
            if u16::from_le_bytes([raw[0], raw[1]]) == AF_INET6 {
                let a = &raw[8..24];
                if a[..10].iter().all(|b| *b == 0) && a[10] == 0xff && a[11] == 0xff {
                    return Err(Errno::EINVAL);
                }
                t.bind_apart(port)?;
                return Ok(0);
            }
        }
        match &s.proto {
            Proto::Tcp(t) => t.bind(ip, port)?,
            Proto::Udp(u) => u.bind(ip, port)?,
        }
        Ok(0)
    })
}

pub fn listen(c: &Caller, fd: usize, backlog: usize) -> SysResult {
    with_socket(c, fd, |_, sock| {
        let s = match sock {
            Sock::Inet(s) => s,
            Sock::Netlink(_) => return Err(Errno::EOPNOTSUPP),
            Sock::Unix(u) => {
                u.listen(backlog as i32 as isize as usize)?;
                return Ok(0);
            }
        };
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
    with_socket(c, fd, |file, sock| {
        let s = match sock {
            Sock::Inet(s) => s,
            Sock::Netlink(_) => return Err(Errno::EOPNOTSUPP),
            Sock::Unix(u) => {
                let child = u.accept(file.nonblocking())?;
                let peer = child.remote().ok().flatten();
                let new = c.process.files.install(
                    OpenFile::new(child, (flags & O_NONBLOCK) | O_RDWR),
                    flags & O_CLOEXEC != 0,
                    0,
                )?;
                if let Err(e) = write_unix(peer.as_ref().map(|a| a.as_slice()), addr, len_ptr) {
                    let _ = c.process.files.close(new);
                    return Err(e);
                }
                return Ok(new);
            }
        };
        let listener = s.tcp().ok_or(Errno::EOPNOTSUPP)?;
        let child = listener.accept(file.nonblocking(), s.recv_deadline())?;
        let peer = child.remote().unwrap_or((ANY, 0));
        let socket = s.accepted(child);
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
    with_socket(c, fd, |file, sock| {
        let s = match sock {
            Sock::Inet(s) => s,
            // The only peer is the kernel.
            Sock::Netlink(n) => {
                n.port(c.process.pid);
                return Ok(0);
            }
            Sock::Unix(u) => {
                if len >= 2 && u16::from_le_bytes(uaccess::read::<2>(addr)?) == AF_UNSPEC {
                    u.disconnect()?;
                    return Ok(0);
                }
                let written = read_unix(addr, len)?;
                u.connect(&unix_name(c, &written, false)?, file.nonblocking())?;
                return Ok(0);
            }
        };
        let to = read_addr(addr, len)?;
        match (&s.proto, to) {
            (Proto::Tcp(t), Some((ip, port))) => {
                t.connect(ip, port, file.nonblocking(), s.send_deadline())?;
            }
            (Proto::Udp(u), Some((ip, port))) => u.connect(ip, port)?,
            (Proto::Udp(u), None) => u.disconnect(),
            (Proto::Tcp(_), None) => return Err(Errno::EAFNOSUPPORT),
        }
        Ok(0)
    })
}

pub fn getsockname(c: &Caller, fd: usize, addr: usize, len_ptr: usize) -> SysResult {
    with_socket(c, fd, |_, sock| {
        let s = match sock {
            Sock::Inet(s) => s,
            Sock::Netlink(n) => {
                return write_nl(n.port(c.process.pid), addr, len_ptr).map(|()| 0);
            }
            Sock::Unix(u) => {
                let local = u.local();
                return write_unix(local.as_ref().map(|a| a.as_slice()), addr, len_ptr).map(|()| 0);
            }
        };
        let local = match &s.proto {
            Proto::Tcp(t) => t.local(),
            Proto::Udp(u) => u.local(),
        };
        write_addr(s.v6, local, addr, len_ptr).map(|()| 0)
    })
}

pub fn getpeername(c: &Caller, fd: usize, addr: usize, len_ptr: usize) -> SysResult {
    with_socket(c, fd, |_, sock| {
        let s = match sock {
            Sock::Inet(s) => s,
            Sock::Netlink(_) => return write_nl(0, addr, len_ptr).map(|()| 0),
            Sock::Unix(u) => {
                let peer = u.remote()?;
                return write_unix(peer.as_ref().map(|a| a.as_slice()), addr, len_ptr).map(|()| 0);
            }
        };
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
    with_socket(c, fd, |file, sock| {
        let s = match sock {
            Sock::Inet(s) => s,
            Sock::Netlink(n) => return n.send(&mut io, c.process.pid),
            Sock::Unix(u) => {
                let to = if addr != 0 {
                    Some(unix_name(c, &read_unix(addr, len)?, false)?)
                } else {
                    None
                };
                refuse_oob(flags as u32)?;
                return u.send(&mut io, to.as_ref(), flags as u32, file.nonblocking());
            }
        };
        let to = if addr != 0 {
            read_addr(addr, len)?
        } else {
            None
        };
        s.send(
            &mut io,
            to,
            Going::default(),
            file.nonblocking(),
            flags as u32,
        )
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
    with_socket(c, fd, |file, sock| {
        let s = match sock {
            Sock::Inet(s) => s,
            Sock::Netlink(n) => {
                let flags = flags as u32;
                let read = n.recv(&mut io, flags, file.nonblocking())?;
                write_nl(0, addr, len_ptr)?;
                return Ok(if flags & MSG_TRUNC != 0 {
                    read.len
                } else {
                    read.copied
                });
            }
            Sock::Unix(u) => {
                let flags = flags as u32;
                refuse_special(flags)?;
                let read = u.recv(&mut io, flags, file.nonblocking())?;
                if u.kind != Kind::Stream {
                    write_unix(read.from.as_ref().map(|a| a.as_slice()), addr, len_ptr)?;
                }
                return Ok(if flags & MSG_TRUNC != 0 {
                    read.len
                } else {
                    read.copied
                });
            }
        };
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

/// A Unix socket has no urgent data.
fn refuse_oob(flags: u32) -> Result<(), Errno> {
    if flags & MSG_OOB != 0 {
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(())
}

/// Nor a queue of errors, which is always empty.
fn refuse_special(flags: u32) -> Result<(), Errno> {
    if flags & MSG_ERRQUEUE != 0 {
        return Err(Errno::EAGAIN);
    }
    refuse_oob(flags)
}

/// One message of `sendmsg`: returns the bytes sent.
fn send_one(c: &Caller, file: &OpenFile, s: Sock, msg: usize, flags: u32) -> SysResult {
    let raw = uaccess::read::<MSGHDR>(msg)?;
    let name = uaccess::get_u64(&raw, 0) as usize;
    let name_len = uaccess::get_u32(&raw, 8) as usize;
    let iov = uaccess::get_u64(&raw, 16) as usize;
    let iov_len = uaccess::get_u64(&raw, 24) as usize;
    let mut io = UserIo::iovec(iov, iov_len)?;
    let s = match s {
        Sock::Inet(s) => s,
        Sock::Netlink(n) => return n.send(&mut io, c.process.pid),
        Sock::Unix(u) => {
            // Descriptors and credentials do not travel: saying so beats
            // a peer that waits for a descriptor that never comes.
            if uaccess::get_u64(&raw, 40) != 0 && uaccess::get_u64(&raw, 32) != 0 {
                return Err(Errno::EOPNOTSUPP);
            }
            let to = if name != 0 {
                Some(unix_name(c, &read_unix(name, name_len)?, false)?)
            } else {
                None
            };
            refuse_oob(flags)?;
            return u.send(&mut io, to.as_ref(), flags, file.nonblocking());
        }
    };
    let to = if name != 0 {
        read_addr(name, name_len)?
    } else {
        None
    };
    let going = match &s.proto {
        Proto::Udp(_) => read_control(
            uaccess::get_u64(&raw, 32) as usize,
            uaccess::get_u64(&raw, 40) as usize,
        )?,
        Proto::Tcp(_) => Going::default(),
    };
    s.send(&mut io, to, going, file.nonblocking(), flags)
}

/// `struct cmsghdr`: its length with the data, a level and a type.
const CMSG: usize = 16;
/// The most ancillary data a message may bring.
const CONTROL_MAX: usize = 1024;

/// What the ancillary data of a datagram asks of how it goes. One that
/// is not known is refused, as it asks for something that would not be
/// done.
fn read_control(at: usize, len: usize) -> Result<Going, Errno> {
    let mut going = Going::default();
    if at == 0 || len < CMSG {
        return Ok(going);
    }
    if len > CONTROL_MAX {
        return Err(Errno::ENOBUFS);
    }
    let mut control = alloc::vec![0u8; len];
    if UserIo::buffer(at, len).take(&mut control)? != len {
        return Err(Errno::EFAULT);
    }
    let mut rest = control.as_slice();
    while rest.len() >= CMSG {
        let size = uaccess::get_u64(rest, 0) as usize;
        if size < CMSG || size > rest.len() {
            return Err(Errno::EINVAL);
        }
        let (level, kind) = (uaccess::get_u32(rest, 8), uaccess::get_u32(rest, 12));
        let data = &rest[CMSG..size];
        let int = || -> Result<u32, Errno> {
            match data.len() {
                1 => Ok(u32::from(data[0])),
                4.. => Ok(uaccess::get_u32(data, 0)),
                _ => Err(Errno::EINVAL),
            }
        };
        match (level as usize, kind as usize) {
            (IPPROTO_IP, IP_PKTINFO) => {
                let from = data.get(4..8).ok_or(Errno::EINVAL)?;
                let from = [from[0], from[1], from[2], from[3]];
                going.from = (from != ANY).then_some(from);
            }
            (IPPROTO_IPV6, IPV6_PKTINFO) => {
                let from = data.get(..20).ok_or(Errno::EINVAL)?;
                if from[..16].iter().any(|b| *b != 0) {
                    if from[..10].iter().any(|b| *b != 0) || from[10..12] != [0xff; 2] {
                        return Err(Errno::EINVAL);
                    }
                    let from = [from[12], from[13], from[14], from[15]];
                    going.from = (from != ANY).then_some(from);
                }
            }
            (IPPROTO_IP, IP_TTL) => {
                going.ttl = Some(
                    u8::try_from(int()?)
                        .ok()
                        .filter(|ttl| *ttl != 0)
                        .ok_or(Errno::EINVAL)?,
                );
            }
            (IPPROTO_IP, IP_TOS) => {
                going.tos = Some(u8::try_from(int()?).map_err(|_| Errno::EINVAL)?);
            }
            (IPPROTO_IP | SOL_SOCKET | SOL_UDP, _) => return Err(Errno::EINVAL),
            // Of IPv6 and of others: Linux passes over what is not for
            // the packet that goes.
            _ => {}
        }
        rest = &rest[size.next_multiple_of(8).min(rest.len())..];
    }
    Ok(going)
}

/// Writes what the socket was asked to tell of a datagram into the
/// ancillary data of `msg`. Returns `MSG_CTRUNC` if it did not all fit.
fn write_control(s: &Socket, came: Option<&Came>, raw: &[u8], msg: usize) -> Result<u32, Errno> {
    let tells = s.tells.load(Ordering::Relaxed);
    let (at, room) = (
        uaccess::get_u64(raw, 32) as usize,
        uaccess::get_u64(raw, 40) as usize,
    );
    let mut out: Vec<u8> = Vec::new();
    let mut put = |level: usize, kind: usize, data: &[u8]| {
        out.resize(out.len().next_multiple_of(8), 0);
        out.extend_from_slice(&((CMSG + data.len()) as u64).to_le_bytes());
        out.extend_from_slice(&(level as u32).to_le_bytes());
        out.extend_from_slice(&(kind as u32).to_le_bytes());
        out.extend_from_slice(data);
    };
    if let Some(came) = came.filter(|_| tells != 0) {
        if tells & TELL_PKTINFO6 != 0 {
            let mut info = [0u8; 20];
            info[10..12].copy_from_slice(&[0xff; 2]);
            info[12..16].copy_from_slice(&came.to);
            info[16..].copy_from_slice(&came.interface.to_le_bytes());
            put(IPPROTO_IPV6, IPV6_PKTINFO, &info);
        }
        if tells & TELL_PKTINFO != 0 {
            let mut info = [0u8; 12];
            info[..4].copy_from_slice(&came.interface.to_le_bytes());
            // The address to answer from, which for what was sent to
            // everybody is the interface's own.
            info[4..8].copy_from_slice(&crate::net::own_address(came.to, came.interface));
            info[8..].copy_from_slice(&came.to);
            put(IPPROTO_IP, IP_PKTINFO, &info);
        }
        if tells & TELL_TTL != 0 {
            put(IPPROTO_IP, IP_TTL, &u32::from(came.ttl).to_le_bytes());
        }
        if tells & TELL_TOS != 0 {
            put(IPPROTO_IP, IP_TOS, &[came.tos]);
        }
    }
    if at == 0 || out.is_empty() {
        uaccess::write_u64(msg + 40, 0)?;
        return Ok(if out.is_empty() { 0 } else { MSG_CTRUNC });
    }
    // Whole items, and the one that does not fit left out.
    let mut fits = 0;
    let mut end = 0;
    while end < out.len() {
        let size = uaccess::get_u64(&out[end..], 0) as usize;
        if end + size > room {
            break;
        }
        fits = end + size;
        end = fits.next_multiple_of(8);
    }
    uaccess::write(at, &out[..fits])?;
    uaccess::write_u64(msg + 40, fits.next_multiple_of(8).min(room) as u64)?;
    Ok(if fits < out.len() { MSG_CTRUNC } else { 0 })
}

/// One message of `recvmsg`: returns the bytes received.
fn recv_one(_: &Caller, file: &OpenFile, s: Sock, msg: usize, flags: u32) -> SysResult {
    let raw = uaccess::read::<MSGHDR>(msg)?;
    let name = uaccess::get_u64(&raw, 0) as usize;
    let iov = uaccess::get_u64(&raw, 16) as usize;
    let iov_len = uaccess::get_u64(&raw, 24) as usize;
    let mut io = UserIo::iovec(iov, iov_len)?;
    let s = match s {
        Sock::Inet(s) => s,
        Sock::Netlink(n) => {
            let read = n.recv(&mut io, flags, file.nonblocking())?;
            if name != 0 {
                write_nl(0, name, msg + 8)?;
            } else {
                uaccess::write_u32(msg + 8, 0)?;
            }
            uaccess::write_u64(msg + 40, 0)?;
            let cut = read.len > read.copied;
            uaccess::write_u32(msg + 48, if cut { MSG_TRUNC } else { 0 })?;
            return Ok(if flags & MSG_TRUNC != 0 {
                read.len
            } else {
                read.copied
            });
        }
        Sock::Unix(u) => {
            refuse_special(flags)?;
            let read = u.recv(&mut io, flags, file.nonblocking())?;
            match &read.from {
                Some(from) if name != 0 => write_unix(Some(from.as_slice()), name, msg + 8)?,
                _ => uaccess::write_u32(msg + 8, 0)?,
            }
            uaccess::write_u64(msg + 40, 0)?;
            let cut = read.len > read.copied;
            uaccess::write_u32(msg + 48, if cut { MSG_TRUNC } else { 0 })?;
            return Ok(if flags & MSG_TRUNC != 0 && u.kind != Kind::Stream {
                read.len
            } else {
                read.copied
            });
        }
    };
    let read = s.recv(&mut io, file.nonblocking(), flags)?;
    match read.from {
        // The length of the name is a field of the message itself.
        Some(from) if name != 0 => write_addr(s.v6, from, name, msg + 8)?,
        _ => uaccess::write_u32(msg + 8, 0)?,
    }
    let cut = write_control(s, read.came.as_ref(), &raw, msg)?;
    let short = if read.truncated { MSG_TRUNC } else { 0 };
    uaccess::write_u32(msg + 48, cut | short)?;
    Ok(if flags & MSG_TRUNC != 0 {
        read.len
    } else {
        read.copied
    })
}

pub fn sendmsg(c: &Caller, fd: usize, msg: usize, flags: usize) -> SysResult {
    with_socket(c, fd, |file, s| send_one(c, file, s, msg, flags as u32))
}

pub fn recvmsg(c: &Caller, fd: usize, msg: usize, flags: usize) -> SysResult {
    with_socket(c, fd, |file, s| recv_one(c, file, s, msg, flags as u32))
}

/// `sendmmsg` and `recvmmsg`: one message after another until one cannot
/// be moved; an error after the first is not reported, as on Linux.
/// `next` says after each how to go on: with which flags, or not at all.
fn many(
    c: &Caller,
    fd: usize,
    vec: usize,
    count: usize,
    flags: usize,
    one: fn(&Caller, &OpenFile, Sock, usize, u32) -> SysResult,
    next: impl Fn(u32) -> Option<u32>,
) -> SysResult {
    with_socket(c, fd, |file, s| {
        let mut flags = flags as u32;
        let mut done = 0;
        for i in 0..count.min(MMSG_MAX) {
            let msg = vec + i * MMSGHDR;
            match one(c, file, s, msg, flags) {
                Ok(n) => uaccess::write_u32(msg + MSGHDR, n as u32)?,
                Err(e) if done == 0 => return Err(e),
                Err(_) => break,
            }
            done += 1;
            match next(flags) {
                Some(then) => flags = then,
                None => break,
            }
        }
        Ok(done)
    })
}

pub fn sendmmsg(c: &Caller, fd: usize, vec: usize, count: usize, flags: usize) -> SysResult {
    many(c, fd, vec, count, flags, send_one, Some)
}

/// `recvmmsg`: waits for each message, or with `MSG_WAITFORONE` for the
/// first. `timeout` is looked at when a message has come and not while
/// one is waited for, as on Linux, which documents it as a bug; what is
/// left of it is written back.
pub fn recvmmsg(
    c: &Caller,
    fd: usize,
    vec: usize,
    count: usize,
    flags: usize,
    timeout: usize,
) -> SysResult {
    let end = if timeout == 0 {
        None
    } else {
        let raw = uaccess::read::<16>(timeout)?;
        let (sec, nsec) = (uaccess::get_u64(&raw, 0), uaccess::get_u64(&raw, 8));
        if sec > i64::MAX as u64 || nsec >= 1_000_000_000 {
            return Err(Errno::EINVAL);
        }
        let ns = sec.saturating_mul(1_000_000_000).saturating_add(nsec);
        Some(now_ns().saturating_add(ns))
    };
    let got = many(c, fd, vec, count, flags, recv_one, |flags| {
        if end.is_some_and(|end| now_ns() >= end) {
            None
        } else if flags & MSG_WAITFORONE != 0 {
            Some(flags | MSG_DONTWAIT)
        } else {
            Some(flags)
        }
    })?;
    if let Some(end) = end {
        let left = end.saturating_sub(now_ns());
        let mut raw = [0u8; 16];
        uaccess::put_u64(&mut raw, 0, left / 1_000_000_000);
        uaccess::put_u64(&mut raw, 8, left % 1_000_000_000);
        uaccess::write(timeout, &raw)?;
    }
    Ok(got)
}

/// Writes a netlink address: the kernel's is port 0.
fn write_nl(port: u32, addr: usize, len_ptr: usize) -> Result<(), Errno> {
    if addr == 0 || len_ptr == 0 {
        return Ok(());
    }
    let room = uaccess::read_u32(len_ptr)? as usize;
    let mut raw = [0u8; NL_LEN];
    raw[..2].copy_from_slice(&AF_NETLINK.to_le_bytes());
    raw[4..8].copy_from_slice(&port.to_le_bytes());
    uaccess::write(addr, &raw[..NL_LEN.min(room)])?;
    uaccess::write_u32(len_ptr, NL_LEN as u32)
}

fn nl_bind(c: &Caller, n: &NetlinkSock, addr: usize, len: usize) -> SysResult {
    if len < NL_LEN {
        return Err(Errno::EINVAL);
    }
    let raw = uaccess::read::<NL_LEN>(addr)?;
    if u16::from_le_bytes([raw[0], raw[1]]) != AF_NETLINK {
        return Err(Errno::EINVAL);
    }
    // Groups, to hear of changes, are taken and never heard from: the
    // machine's addresses do not change while it runs.
    n.bind(uaccess::get_u32(&raw, 4), c.process.pid)?;
    Ok(0)
}

pub fn shutdown(c: &Caller, fd: usize, how: usize) -> SysResult {
    with_socket(c, fd, |_, sock| {
        let s = match sock {
            Sock::Inet(s) => s,
            Sock::Netlink(n) => {
                match how {
                    0 | 2 => n.shutdown(true),
                    1 => {}
                    _ => return Err(Errno::EINVAL),
                }
                return Ok(0);
            }
            Sock::Unix(u) => {
                let (read, write) = match how {
                    0 => (true, false),
                    1 => (false, true),
                    2 => (true, true),
                    _ => return Err(Errno::EINVAL),
                };
                u.shutdown(read, write)?;
                return Ok(0);
            }
        };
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
