//! A socket as a file: what a descriptor of one refers to.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::{S_IFSOCK, Stat};
use jk_core::net::wire::Ip4;
use jk_hal::sync::SpinLock;
use jk_hal::time::now_ns;

use super::tcp::TcpSock;
use super::udp::{Came, Going, UdpSock};
use crate::fs::{Events, File, PollHub};
use crate::signal::{self, SIGPIPE, SigInfo};
use crate::uaccess::{self, UserIo};

pub const MSG_OOB: u32 = 0x1;
pub const MSG_PEEK: u32 = 0x2;
pub const MSG_CTRUNC: u32 = 0x8;
pub const MSG_TRUNC: u32 = 0x20;
pub const MSG_DONTWAIT: u32 = 0x40;
pub const MSG_WAITALL: u32 = 0x100;
pub const MSG_ERRQUEUE: u32 = 0x2000;
pub const MSG_NOSIGNAL: u32 = 0x4000;
const MSG_MORE: u32 = 0x8000;
pub const MSG_WAITFORONE: u32 = 0x1_0000;

pub enum Proto {
    Tcp(Arc<TcpSock>),
    Udp(Arc<UdpSock>),
}

pub struct Socket {
    /// Made as `AF_INET6`: addresses are given and taken in that form,
    /// though only the IPv4 ones inside it lead anywhere.
    pub v6: bool,
    /// `IPV6_V6ONLY`: the socket wants no IPv4 traffic, which here is
    /// all the traffic there is.
    pub v6only: AtomicBool,
    pub proto: Proto,
    /// How long a read and a write wait, in nanoseconds; 0 for ever.
    pub rcv_timeout: AtomicU64,
    pub snd_timeout: AtomicU64,
    /// Options that ask for nothing this kernel would do differently, by
    /// level and name: kept to be told back.
    pub kept: SpinLock<BTreeMap<(usize, usize), i32>>,
    /// What `recvmsg` says of a datagram besides its bytes: the `TELL_`
    /// bits.
    pub tells: AtomicU32,
}

/// `IP_PKTINFO`, `IP_RECVTTL`, `IP_RECVTOS` and `IPV6_RECVPKTINFO`.
pub const TELL_PKTINFO: u32 = 1;
pub const TELL_TTL: u32 = 2;
pub const TELL_TOS: u32 = 4;
pub const TELL_PKTINFO6: u32 = 8;

/// What a read brought.
pub struct Read {
    pub copied: usize,
    pub from: Option<(Ip4, u16)>,
    /// The datagram was longer than the room given.
    pub truncated: bool,
    /// The datagram's real length.
    pub len: usize,
    pub came: Option<Came>,
}

impl Socket {
    pub fn new(v6: bool, proto: Proto) -> Arc<Socket> {
        Arc::new(Socket {
            v6,
            v6only: AtomicBool::new(false),
            proto,
            rcv_timeout: AtomicU64::new(0),
            snd_timeout: AtomicU64::new(0),
            kept: SpinLock::new(BTreeMap::new()),
            tells: AtomicU32::new(0),
        })
    }

    /// The socket of a connection this listener took: it starts with the
    /// listener's options.
    pub fn accepted(&self, child: Arc<TcpSock>) -> Arc<Socket> {
        let timeout = |of: &AtomicU64| AtomicU64::new(of.load(Ordering::Relaxed));
        Arc::new(Socket {
            v6: self.v6,
            v6only: AtomicBool::new(self.v6only.load(Ordering::Relaxed)),
            proto: Proto::Tcp(child),
            rcv_timeout: timeout(&self.rcv_timeout),
            snd_timeout: timeout(&self.snd_timeout),
            kept: SpinLock::new(self.kept.lock().clone()),
            tells: AtomicU32::new(self.tells.load(Ordering::Relaxed)),
        })
    }

    pub fn tcp(&self) -> Option<&Arc<TcpSock>> {
        match &self.proto {
            Proto::Tcp(t) => Some(t),
            Proto::Udp(_) => None,
        }
    }

    /// When a write that starts now gives up: `SO_SNDTIMEO`.
    pub fn send_deadline(&self) -> Option<u64> {
        deadline(&self.snd_timeout)
    }

    /// When a read or an `accept` that starts now gives up:
    /// `SO_RCVTIMEO`.
    pub fn recv_deadline(&self) -> Option<u64> {
        deadline(&self.rcv_timeout)
    }

    pub fn send(
        &self,
        io: &mut UserIo,
        to: Option<(Ip4, u16)>,
        going: Going,
        nonblock: bool,
        flags: u32,
    ) -> Result<usize, Errno> {
        let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
        if flags & MSG_OOB != 0 {
            // Urgent data would arrive in line, as any other.
            return Err(Errno::EOPNOTSUPP);
        }
        let result = match &self.proto {
            Proto::Tcp(tcp) => {
                if to.is_some() && tcp.remote().is_none() {
                    return Err(Errno::ENOTCONN);
                }
                let deadline = self.send_deadline();
                tcp.wait_writable(nonblock, deadline)?;
                tcp.send(io, nonblock, deadline)
            }
            // One datagram out of several calls is not put together.
            Proto::Udp(_) if flags & MSG_MORE != 0 => Err(Errno::EOPNOTSUPP),
            Proto::Udp(udp) => udp.send(to, going, io),
        };
        if result == Err(Errno::EPIPE) && flags & MSG_NOSIGNAL == 0 {
            signal::send_thread(&crate::sched::current(), SigInfo::kernel(SIGPIPE));
        }
        result
    }

    pub fn recv(&self, io: &mut UserIo, nonblock: bool, flags: u32) -> Result<Read, Errno> {
        let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
        let peek = flags & MSG_PEEK != 0;
        if flags & MSG_ERRQUEUE != 0 {
            // No error is ever queued there.
            return Err(Errno::EAGAIN);
        }
        if flags & MSG_OOB != 0 {
            return Err(match &self.proto {
                Proto::Tcp(_) => Errno::EINVAL,
                Proto::Udp(_) => Errno::EOPNOTSUPP,
            });
        }
        let deadline = self.recv_deadline();
        match &self.proto {
            Proto::Tcp(tcp) => {
                let all = flags & MSG_WAITALL != 0 && !nonblock;
                let copied = tcp.recv(io, nonblock, peek, all, deadline)?;
                Ok(Read {
                    copied,
                    from: None,
                    truncated: false,
                    len: copied,
                    came: None,
                })
            }
            Proto::Udp(udp) => {
                let d = udp.recv(io, nonblock, peek, deadline)?;
                Ok(Read {
                    copied: d.copied,
                    from: Some(d.from),
                    truncated: d.len > d.copied,
                    len: d.len,
                    came: Some(d.came),
                })
            }
        }
    }
}

fn deadline(timeout: &AtomicU64) -> Option<u64> {
    let timeout = timeout.load(Ordering::Relaxed);
    (timeout != 0).then(|| now_ns().saturating_add(timeout))
}

impl File for Socket {
    fn read(&self, io: &mut UserIo, nonblock: bool) -> Result<usize, Errno> {
        self.recv(io, nonblock, 0).map(|r| r.copied)
    }

    fn write(&self, io: &mut UserIo, nonblock: bool) -> Result<usize, Errno> {
        self.send(io, None, Going::default(), nonblock, 0)
    }

    fn poll(&self) -> Events {
        match &self.proto {
            Proto::Tcp(t) => t.poll(),
            Proto::Udp(u) => u.poll(),
        }
    }

    fn hub(&self) -> Option<&PollHub> {
        Some(match &self.proto {
            Proto::Tcp(t) => &t.hub,
            Proto::Udp(u) => &u.hub,
        })
    }

    fn ioctl(&self, cmd: usize, arg: usize) -> Result<usize, Errno> {
        const FIONREAD: usize = 0x541b;
        const TIOCOUTQ: usize = 0x5411;
        let value = match (cmd, &self.proto) {
            (FIONREAD, Proto::Tcp(t)) => t.readable(),
            (FIONREAD, Proto::Udp(u)) => u.readable(),
            (TIOCOUTQ, Proto::Tcp(t)) => t.unsent(),
            (TIOCOUTQ, Proto::Udp(_)) => 0,
            _ => return Err(Errno::ENOTTY),
        };
        uaccess::write_u32(arg, value.min(i32::MAX as usize) as u32)?;
        Ok(0)
    }

    fn stat(&self) -> Stat {
        Stat {
            mode: S_IFSOCK | 0o777,
            nlink: 1,
            blksize: 4096,
            ..Stat::default()
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        match &self.proto {
            Proto::Tcp(t) => t.close(),
            Proto::Udp(u) => u.close(),
        }
    }
}
