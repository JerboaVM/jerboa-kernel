//! The options of sockets.
//!
//! An option is one of three things. Most do what they do on Linux. Some
//! ask for nothing that would be different here (a hint, or how this
//! kernel behaves anyway): [`hint`] lists them with what a socket starts
//! with, and they are kept and told back. Any other is `ENOPROTOOPT`, so
//! that a program is not told that something was done that was not.

use core::sync::atomic::Ordering;

use jk_core::abi::errno::Errno;

use super::net::{
    AF_INET, AF_INET6, AF_NETLINK, AF_UNIX, SOCK_DGRAM, SOCK_RAW, SOCK_SEQPACKET, SOCK_STREAM,
    Sock, with_socket,
};
use super::{Caller, SysResult};
use crate::net::TTL;
use crate::net::socket::{Proto, Socket, TELL_PKTINFO, TELL_PKTINFO6, TELL_TOS, TELL_TTL};
use crate::net::unix::Kind;
use crate::uaccess;

pub const SOL_SOCKET: usize = 1;
pub const SOL_UDP: usize = 17;
const SOL_NETLINK: usize = 270;
pub const IPPROTO_IP: usize = 0;
const IPPROTO_TCP: usize = 6;
pub const IPPROTO_IPV6: usize = 41;

pub const IP_TOS: usize = 1;
pub const IP_TTL: usize = 2;
const IP_OPTIONS: usize = 4;
pub const IP_PKTINFO: usize = 8;
const IP_RECVTTL: usize = 12;
const IP_RECVTOS: usize = 13;
const IP_MTU: usize = 14;
const IP_MULTICAST_IF: usize = 32;
const IP_ADD_MEMBERSHIP: usize = 35;
const IP_DROP_MEMBERSHIP: usize = 36;
const IP_ADD_SOURCE_MEMBERSHIP: usize = 39;
const IP_DROP_SOURCE_MEMBERSHIP: usize = 40;
const MCAST_JOIN_GROUP: usize = 42;
const MCAST_LEAVE_GROUP: usize = 45;
const MCAST_JOIN_SOURCE_GROUP: usize = 46;
const MCAST_LEAVE_SOURCE_GROUP: usize = 47;

const IPV6_JOIN_GROUP: usize = 20;
const IPV6_LEAVE_GROUP: usize = 21;
const IPV6_V6ONLY: usize = 26;
const IPV6_RECVPKTINFO: usize = 49;
pub const IPV6_PKTINFO: usize = 50;

const SO_REUSEADDR: usize = 2;
const SO_TYPE: usize = 3;
const SO_ERROR: usize = 4;
const SO_BROADCAST: usize = 6;
const SO_SNDBUF: usize = 7;
const SO_RCVBUF: usize = 8;
const SO_KEEPALIVE: usize = 9;
const SO_LINGER: usize = 13;
const SO_REUSEPORT: usize = 15;
const SO_PASSCRED: usize = 16;
const SO_PEERCRED: usize = 17;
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
const TCP_SYNCNT: usize = 7;
const TCP_INFO: usize = 11;
const TCP_CONGESTION: usize = 13;
const TCP_USER_TIMEOUT: usize = 18;
const TCP_ULP: usize = 31;

/// The one way of sharing a line this kernel has, by the name Linux has
/// for it.
const CONGESTION: &[u8] = b"reno";
/// The room `TCP_CONGESTION` and `TCP_ULP` have for a name.
const NAME_LEN: usize = 16;

/// What a socket starts with of an option that is kept and changes
/// nothing; `None` for an option that is not one of those.
fn hint(level: usize, name: usize) -> Option<i32> {
    Some(match (level, name) {
        (IPPROTO_TCP, name) => match name {
            // How long a peer's last words are waited for, how early a
            // connection is handed over, how eagerly acknowledgements go.
            8 => 60, // LINGER2
            9 => 0,  // DEFER_ACCEPT
            12 => 1, // QUICKACK
            10 => 0, // WINDOW_CLAMP
            16 => 0, // THIN_LINEAR_TIMEOUTS
            // Data in the SYN: without it, it goes right after.
            23 | 30 | 34 => 0,
            25 => -1, // NOTSENT_LOWAT
            _ => return None,
        },
        (IPPROTO_IP, name) => match name {
            // No packet with options is ever handed over.
            6 | 7 => 0,
            10 => 1, // MTU_DISCOVER: nothing is ever cut in pieces.
            // RECVERR: no error of the way is reported; a send that the
            // machine itself cannot do says so.
            11 => 0,
            15 => 0, // FREEBIND: `bind` says whether it can.
            24 => 0, // BIND_ADDRESS_NO_PORT
            // How multicast is sent. Joining a group is refused.
            33 | 34 | 49 => 1,
            IP_MULTICAST_IF | 50 => 0,
            _ => return None,
        },
        // Of packets of IPv6, which there are none of.
        (IPPROTO_IPV6, name) => match name {
            16 | 18 => -1,
            19 | 23 | 29 | 70 => 1,
            17 | 24 | 25 | 51 | 53 | 56 | 58 | 60 | 62 | 66 | 67 | 72 | 76 | 78 => 0,
            _ => return None,
        },
        _ => return None,
    })
}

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
    with_socket(c, fd, |_, sock| {
        let s = match sock {
            Sock::Inet(s) => s,
            Sock::Netlink(_) => {
                // Buffer sizes and the options of netlink itself
                // (memberships, extended acknowledgements, strict checks)
                // change nothing in what is answered.
                return match level {
                    SOL_SOCKET | SOL_NETLINK => Ok(0),
                    _ => Err(Errno::ENOPROTOOPT),
                };
            }
            Sock::Unix(u) => {
                match (level, name) {
                    (SOL_SOCKET, SO_RCVTIMEO) => {
                        u.rcv_timeout
                            .store(read_timeval(value, len)?, Ordering::Relaxed);
                    }
                    (SOL_SOCKET, SO_SNDTIMEO) => {
                        u.snd_timeout
                            .store(read_timeval(value, len)?, Ordering::Relaxed);
                    }
                    // The sizes are the kernel's own, and the others are
                    // about networks.
                    (
                        SOL_SOCKET,
                        SO_SNDBUF | SO_RCVBUF | SO_REUSEADDR | SO_REUSEPORT | SO_KEEPALIVE
                        | SO_BROADCAST | SO_LINGER,
                    ) => {}
                    // Credentials are never passed: who asks for them
                    // would wait for what does not come.
                    _ => return Err(Errno::ENOPROTOOPT),
                }
                return Ok(0);
            }
        };
        let int = || -> Result<i32, Errno> {
            if len < 4 {
                return Err(Errno::EINVAL);
            }
            Ok(uaccess::read_u32(value)? as i32)
        };
        // The options of IPv4 may also come as one byte.
        let byte = || match len {
            1..4 => Ok(i32::from(uaccess::read::<1>(value)?[0])),
            _ => int(),
        };
        let keep = |value: i32| {
            s.kept.lock().insert((level, name), value);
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
            (SOL_SOCKET, SO_REUSEADDR | SO_REUSEPORT, Proto::Udp(u)) => u.set_reuse(int()? != 0),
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
            (SOL_SOCKET, SO_BROADCAST, proto) => {
                let on = int()? != 0;
                if let Proto::Udp(u) = proto {
                    u.set_broadcast(on);
                }
                keep(i32::from(on));
            }
            // Of a connection, asked of a socket that has none.
            (SOL_SOCKET, SO_KEEPALIVE, _) => keep(i32::from(int()? != 0)),
            (SOL_SOCKET, SO_SNDBUF, _) => keep(int()?.max(0)),
            (SOL_SOCKET, SO_LINGER, _) => {}
            (IPPROTO_TCP, TCP_NODELAY, Proto::Tcp(t)) => {
                let on = int()? != 0;
                t.set_options(|o| o.nodelay = on);
            }
            (IPPROTO_TCP, TCP_CORK, Proto::Tcp(t)) => {
                let on = int()? != 0;
                t.set_options(|o| o.cork = on);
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
            (IPPROTO_TCP, TCP_SYNCNT, Proto::Tcp(t)) => {
                let n = int()?;
                if !(1..=127).contains(&n) {
                    return Err(Errno::EINVAL);
                }
                t.set_options(|o| o.syn_retries = n as u32);
            }
            (IPPROTO_TCP, TCP_MAXSEG, Proto::Tcp(t)) => {
                let n = int()?;
                if n != 0 && !(88..=32767).contains(&n) {
                    return Err(Errno::EINVAL);
                }
                t.set_options(|o| o.mss = (n != 0).then_some(n as u16));
            }
            (IPPROTO_TCP, TCP_USER_TIMEOUT, Proto::Tcp(t)) => {
                let n = u32::try_from(int()?).map_err(|_| Errno::EINVAL)?;
                t.set_options(|o| o.user_timeout = n);
            }
            (IPPROTO_TCP, TCP_CONGESTION, Proto::Tcp(_)) => {
                let mut asked = [0u8; NAME_LEN];
                let len = len.min(NAME_LEN);
                if len == 0 {
                    return Err(Errno::EINVAL);
                }
                uaccess::UserIo::buffer(value, len).take(&mut asked[..len])?;
                if asked.split(|b| *b == 0).next() != Some(CONGESTION) {
                    return Err(Errno::ENOENT);
                }
            }
            // Encryption by the kernel, among others: there is none.
            (IPPROTO_TCP, TCP_ULP, Proto::Tcp(_)) => return Err(Errno::ENOENT),
            (IPPROTO_IPV6, _, _) if !s.v6 => return Err(Errno::ENOPROTOOPT),
            (IPPROTO_IPV6, IPV6_V6ONLY, _) => {
                s.v6only.store(int()? != 0, Ordering::Relaxed);
            }
            (IPPROTO_IPV6, IPV6_RECVPKTINFO, _) => tell(s, TELL_PKTINFO6, int()? != 0),
            (IPPROTO_IP, IP_PKTINFO, _) => tell(s, TELL_PKTINFO, byte()? != 0),
            (IPPROTO_IP, IP_RECVTTL, _) => tell(s, TELL_TTL, byte()? != 0),
            (IPPROTO_IP, IP_RECVTOS, _) => tell(s, TELL_TOS, byte()? != 0),
            (IPPROTO_IP, IP_TTL, proto) => {
                let ttl = match byte()? {
                    -1 => TTL,
                    n => u8::try_from(n)
                        .ok()
                        .filter(|n| *n != 0)
                        .ok_or(Errno::EINVAL)?,
                };
                match proto {
                    Proto::Tcp(t) => t.set_options(|o| o.ttl = ttl),
                    Proto::Udp(u) => u.set_ttl(ttl),
                }
                keep(i32::from(ttl));
            }
            (IPPROTO_IP, IP_TOS, proto) => {
                let tos = byte()? as u8;
                let tos = match proto {
                    Proto::Tcp(t) => {
                        // The last two bits are the connection's own.
                        t.set_options(|o| o.tos = tos & !3);
                        tos & !3
                    }
                    Proto::Udp(u) => {
                        u.set_tos(tos);
                        tos
                    }
                };
                keep(i32::from(tos));
            }
            // None, which is what there is.
            (IPPROTO_IP, IP_OPTIONS, _) if len == 0 => {}
            // No packet of a group reaches this machine: whoever joins
            // one would wait for what never comes.
            (
                IPPROTO_IP,
                IP_ADD_MEMBERSHIP
                | IP_ADD_SOURCE_MEMBERSHIP
                | MCAST_JOIN_GROUP
                | MCAST_JOIN_SOURCE_GROUP,
                _,
            )
            | (IPPROTO_IPV6, IPV6_JOIN_GROUP | MCAST_JOIN_GROUP | MCAST_JOIN_SOURCE_GROUP, _) => {
                return Err(Errno::ENODEV);
            }
            (
                IPPROTO_IP,
                IP_DROP_MEMBERSHIP
                | IP_DROP_SOURCE_MEMBERSHIP
                | MCAST_LEAVE_GROUP
                | MCAST_LEAVE_SOURCE_GROUP,
                _,
            )
            | (IPPROTO_IPV6, IPV6_LEAVE_GROUP | MCAST_LEAVE_GROUP | MCAST_LEAVE_SOURCE_GROUP, _) => {
                return Err(Errno::EADDRNOTAVAIL);
            }
            (IPPROTO_TCP, _, Proto::Udp(_)) => return Err(Errno::ENOPROTOOPT),
            (IPPROTO_IP, IP_MULTICAST_IF, _) if len >= 8 => {
                // A structure with the group first and then the address.
                keep(uaccess::read_u32(value + 4)? as i32);
            }
            (IPPROTO_TCP | IPPROTO_IP | IPPROTO_IPV6, _, _) if hint(level, name).is_some() => {
                keep(if level == IPPROTO_IP { byte()? } else { int()? });
            }
            _ => return Err(Errno::ENOPROTOOPT),
        }
        Ok(0)
    })
}

fn tell(s: &Socket, bit: u32, on: bool) {
    if on {
        s.tells.fetch_or(bit, Ordering::Relaxed);
    } else {
        s.tells.fetch_and(!bit, Ordering::Relaxed);
    }
}

pub fn getsockopt(
    c: &Caller,
    fd: usize,
    level: usize,
    name: usize,
    value: usize,
    len_ptr: usize,
) -> SysResult {
    with_socket(c, fd, |_, sock| {
        let s = match sock {
            Sock::Inet(s) => s,
            Sock::Netlink(_) => {
                let value_of = match (level, name) {
                    (SOL_SOCKET, SO_TYPE) => SOCK_RAW as i32,
                    (SOL_SOCKET, SO_DOMAIN) => i32::from(AF_NETLINK),
                    (SOL_SOCKET, SO_PROTOCOL | SO_ERROR | SO_ACCEPTCONN) => 0,
                    (SOL_SOCKET, SO_SNDBUF | SO_RCVBUF) => 212_992,
                    _ => return Err(Errno::ENOPROTOOPT),
                };
                let room = uaccess::read_u32(len_ptr)? as usize;
                uaccess::write(value, &value_of.to_le_bytes()[..4.min(room)])?;
                uaccess::write_u32(len_ptr, 4)?;
                return Ok(0);
            }
            Sock::Unix(u) => {
                let room = uaccess::read_u32(len_ptr)? as usize;
                let mut out = [0u8; 16];
                let mut len = 4;
                let mut int = |v: i32| out[..4].copy_from_slice(&v.to_le_bytes());
                match (level, name) {
                    (SOL_SOCKET, SO_TYPE) => int(match u.kind {
                        Kind::Stream => SOCK_STREAM,
                        Kind::Dgram => SOCK_DGRAM,
                        Kind::SeqPacket => SOCK_SEQPACKET,
                    } as i32),
                    (SOL_SOCKET, SO_DOMAIN) => int(i32::from(AF_UNIX)),
                    (SOL_SOCKET, SO_ACCEPTCONN) => int(i32::from(u.is_listening())),
                    (SOL_SOCKET, SO_SNDBUF | SO_RCVBUF) => int(212_992),
                    (SOL_SOCKET, SO_PEERCRED) => {
                        // One user and, without `fork`, one process: the
                        // peer is this one.
                        if u.kind != Kind::Dgram {
                            u.remote()?;
                        }
                        out[..4].copy_from_slice(&c.process.pid.to_le_bytes());
                        len = 12;
                    }
                    (SOL_SOCKET, SO_RCVTIMEO | SO_SNDTIMEO) => {
                        let ns = if name == SO_RCVTIMEO {
                            &u.rcv_timeout
                        } else {
                            &u.snd_timeout
                        }
                        .load(Ordering::Relaxed);
                        out[..8].copy_from_slice(&(ns / 1_000_000_000).to_le_bytes());
                        out[8..].copy_from_slice(&(ns % 1_000_000_000 / 1000).to_le_bytes());
                        len = 16;
                    }
                    (
                        SOL_SOCKET,
                        SO_ERROR | SO_PROTOCOL | SO_REUSEADDR | SO_REUSEPORT | SO_KEEPALIVE
                        | SO_BROADCAST | SO_PASSCRED,
                    ) => int(0),
                    (SOL_SOCKET, SO_LINGER) => len = 8,
                    _ => return Err(Errno::ENOPROTOOPT),
                }
                let len = len.min(room);
                uaccess::write(value, &out[..len])?;
                uaccess::write_u32(len_ptr, len as u32)?;
                return Ok(0);
            }
        };
        let room = uaccess::read_u32(len_ptr)? as usize;
        let mut out = [0u8; 16];
        let mut len = 4;
        let mut int = |v: i32| out[..4].copy_from_slice(&v.to_le_bytes());
        let opts = s.tcp().map(|t| t.options());
        let kept = |otherwise: i32| {
            let kept = s.kept.lock().get(&(level, name)).copied();
            kept.unwrap_or(otherwise)
        };
        let told = |bit: u32| i32::from(s.tells.load(Ordering::Relaxed) & bit != 0);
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
            (SOL_SOCKET, SO_REUSEADDR | SO_REUSEPORT) => int(i32::from(match &s.proto {
                Proto::Tcp(_) => opts.is_some_and(|o| o.reuse),
                Proto::Udp(u) => u.reuse(),
            })),
            (SOL_SOCKET, SO_KEEPALIVE) => {
                int(opts.map_or_else(|| kept(0), |o| i32::from(o.keepalive)))
            }
            (SOL_SOCKET, SO_SNDBUF) => {
                int(opts.map_or_else(|| kept(212_992), |o| o.snd_buf as i32))
            }
            (SOL_SOCKET, SO_RCVBUF) => int(match &s.proto {
                Proto::Tcp(t) => t.options().rcv_buf as i32,
                Proto::Udp(u) => u.rcv_buf() as i32,
            }),
            (SOL_SOCKET, SO_BROADCAST) => int(kept(0)),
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
            (IPPROTO_TCP, TCP_INFO) => {
                let info = s.tcp().ok_or(Errno::ENOPROTOOPT)?.info().encode();
                let len = info.len().min(room);
                uaccess::write(value, &info[..len])?;
                uaccess::write_u32(len_ptr, len as u32)?;
                return Ok(0);
            }
            (IPPROTO_TCP, TCP_CORK) => int(i32::from(opts.ok_or(Errno::ENOPROTOOPT)?.cork)),
            (IPPROTO_TCP, TCP_SYNCNT) => int(opts.ok_or(Errno::ENOPROTOOPT)?.syn_retries as i32),
            (IPPROTO_TCP, TCP_USER_TIMEOUT) => {
                int(opts.ok_or(Errno::ENOPROTOOPT)?.user_timeout as i32)
            }
            (IPPROTO_TCP, TCP_CONGESTION) => {
                opts.ok_or(Errno::ENOPROTOOPT)?;
                out[..CONGESTION.len()].copy_from_slice(CONGESTION);
                len = NAME_LEN;
            }
            (IPPROTO_TCP, TCP_ULP) => {
                opts.ok_or(Errno::ENOPROTOOPT)?;
                len = 0;
            }
            (IPPROTO_TCP, _) if opts.is_none() => return Err(Errno::ENOPROTOOPT),
            (IPPROTO_IPV6, _) if !s.v6 => return Err(Errno::ENOPROTOOPT),
            (IPPROTO_IPV6, IPV6_V6ONLY) => int(i32::from(s.v6only.load(Ordering::Relaxed))),
            (IPPROTO_IPV6, IPV6_RECVPKTINFO) => int(told(TELL_PKTINFO6)),
            (IPPROTO_IP, IP_PKTINFO) => int(told(TELL_PKTINFO)),
            (IPPROTO_IP, IP_RECVTTL) => int(told(TELL_TTL)),
            (IPPROTO_IP, IP_RECVTOS) => int(told(TELL_TOS)),
            (IPPROTO_IP, IP_TTL) => int(kept(i32::from(TTL))),
            (IPPROTO_IP, IP_TOS) => int(kept(0)),
            (IPPROTO_IP, IP_MTU) => {
                let mtu = match &s.proto {
                    Proto::Tcp(t) => t.mtu(),
                    Proto::Udp(u) => u
                        .remote()
                        .and_then(|to| crate::net::route(to.0, u.local().0).ok())
                        .map(|route| route.mtu),
                };
                int(mtu.ok_or(Errno::ENOTCONN)? as i32);
            }
            (IPPROTO_IP, IP_OPTIONS) => len = 0,
            (IPPROTO_TCP | IPPROTO_IP | IPPROTO_IPV6, _) => {
                int(kept(hint(level, name).ok_or(Errno::ENOPROTOOPT)?));
            }
            _ => return Err(Errno::ENOPROTOOPT),
        }
        let len = len.min(room);
        if len > 0 {
            uaccess::write(value, &out[..len])?;
        }
        uaccess::write_u32(len_ptr, len as u32)?;
        Ok(0)
    })
}
