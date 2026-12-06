//! A socket as a file: what a descriptor of one refers to.

use alloc::sync::Arc;
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::{S_IFSOCK, Stat};
use jk_core::net::wire::Ip4;
use jk_hal::time::now_ns;

use super::tcp::TcpSock;
use super::udp::UdpSock;
use crate::fs::{Events, File, PollHub};
use crate::signal::{self, SIGPIPE, SigInfo};
use crate::uaccess::{self, UserIo};

pub const MSG_PEEK: u32 = 0x2;
pub const MSG_TRUNC: u32 = 0x20;
pub const MSG_DONTWAIT: u32 = 0x40;
pub const MSG_WAITALL: u32 = 0x100;
pub const MSG_NOSIGNAL: u32 = 0x4000;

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
}

/// What a read brought.
pub struct Read {
    pub copied: usize,
    pub from: Option<(Ip4, u16)>,
    /// The datagram was longer than the room given.
    pub truncated: bool,
    /// The datagram's real length.
    pub len: usize,
}

impl Socket {
    pub fn new(v6: bool, proto: Proto) -> Arc<Socket> {
        Arc::new(Socket {
            v6,
            v6only: AtomicBool::new(false),
            proto,
            rcv_timeout: AtomicU64::new(0),
            snd_timeout: AtomicU64::new(0),
        })
    }

    pub fn tcp(&self) -> Option<&Arc<TcpSock>> {
        match &self.proto {
            Proto::Tcp(t) => Some(t),
            Proto::Udp(_) => None,
        }
    }

    pub fn send(
        &self,
        io: &mut UserIo,
        to: Option<(Ip4, u16)>,
        nonblock: bool,
        flags: u32,
    ) -> Result<usize, Errno> {
        let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
        let result = match &self.proto {
            Proto::Tcp(tcp) => {
                if to.is_some() && tcp.remote().is_none() {
                    return Err(Errno::ENOTCONN);
                }
                tcp.wait_writable(nonblock)?;
                tcp.send(io, nonblock)
            }
            Proto::Udp(udp) => udp.send(to, io),
        };
        if result == Err(Errno::EPIPE) && flags & MSG_NOSIGNAL == 0 {
            signal::send_thread(&crate::sched::current(), SigInfo::kernel(SIGPIPE));
        }
        result
    }

    pub fn recv(&self, io: &mut UserIo, nonblock: bool, flags: u32) -> Result<Read, Errno> {
        let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
        let peek = flags & MSG_PEEK != 0;
        let timeout = self.rcv_timeout.load(Ordering::Relaxed);
        let deadline = (timeout != 0).then(|| now_ns() + timeout);
        match &self.proto {
            Proto::Tcp(tcp) => {
                let all = flags & MSG_WAITALL != 0 && !nonblock;
                let copied = tcp.recv(io, nonblock, peek, all, deadline)?;
                Ok(Read {
                    copied,
                    from: None,
                    truncated: false,
                    len: copied,
                })
            }
            Proto::Udp(udp) => {
                let d = udp.recv(io, nonblock, peek, deadline)?;
                Ok(Read {
                    copied: d.copied,
                    from: Some(d.from),
                    truncated: d.len > d.copied,
                    len: d.len,
                })
            }
        }
    }
}

impl File for Socket {
    fn read(&self, io: &mut UserIo, nonblock: bool) -> Result<usize, Errno> {
        self.recv(io, nonblock, 0).map(|r| r.copied)
    }

    fn write(&self, io: &mut UserIo, nonblock: bool) -> Result<usize, Errno> {
        self.send(io, None, nonblock, 0)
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
