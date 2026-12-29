//! UDP sockets.
//!
//! A datagram is small and is copied: into the packet when it is sent,
//! out of the page it arrived in when it is queued. Sockets share a port
//! when every one of them asked to with `SO_REUSEADDR` or `SO_REUSEPORT`:
//! a datagram goes to the one connected to its sender, else to one that
//! is not connected, as on Linux.
//! A datagram larger than the way out carries is refused, not cut into
//! fragments.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::net::wire::{Ip4, Ipv4, PROTO_UDP, Sum, UDP_LEN, Udp};
use jk_hal::sync::SpinLock;

use super::buf::Bytes;
use super::{ANY, L4};
use crate::dev::net::Packet;
use crate::fs::{Events, POLLIN, POLLOUT, POLLRDNORM, POLLWRNORM, PollHub, wait_result};
use crate::uaccess::UserIo;

type Addr = (Ip4, u16);

/// The most a datagram carries: what fits an IPv4 packet.
const MAX: usize = 65535 - 20 - UDP_LEN;
const RCV_DEFAULT: usize = 256 * 1024;

/// The sockets bound to each port, in the order they were bound.
static SOCKS: SpinLock<BTreeMap<u16, Vec<Arc<UdpSock>>>> = SpinLock::new(BTreeMap::new());

/// How a datagram came: what `recvmsg` can be asked to say of it.
#[derive(Clone, Copy, Default)]
pub struct Came {
    /// The address it was sent to, and the interface it came in by.
    pub to: Ip4,
    pub interface: u32,
    pub ttl: u8,
    pub tos: u8,
}

/// How one datagram is to go, where the program says so with it.
#[derive(Clone, Copy, Default)]
pub struct Going {
    /// The address it leaves from.
    pub from: Option<Ip4>,
    pub ttl: Option<u8>,
    pub tos: Option<u8>,
}

#[derive(Clone)]
struct Queued {
    from: Addr,
    came: Came,
    data: Vec<u8>,
}

struct Inner {
    local: Addr,
    bound: bool,
    remote: Option<Addr>,
    queue: VecDeque<Queued>,
    queued: usize,
    rcv_buf: usize,
    shut_rd: bool,
    /// It may send to everybody (`SO_BROADCAST`).
    broadcast: bool,
    ttl: u8,
    tos: u8,
}

pub struct UdpSock {
    pub hub: Arc<PollHub>,
    /// The port may be shared. Outside `inner`: a bind reads it of the
    /// other sockets while it holds its own.
    reuse: AtomicBool,
    inner: SpinLock<Inner>,
}

/// A datagram read: the bytes copied, who sent it and its real length.
pub struct Datagram {
    pub copied: usize,
    pub from: Addr,
    pub came: Came,
    pub len: usize,
}

impl UdpSock {
    pub fn new() -> Arc<UdpSock> {
        Arc::new(UdpSock {
            hub: Arc::new(PollHub::new()),
            reuse: AtomicBool::new(false),
            inner: SpinLock::new(Inner {
                local: (ANY, 0),
                bound: false,
                remote: None,
                queue: VecDeque::new(),
                queued: 0,
                rcv_buf: RCV_DEFAULT,
                shut_rd: false,
                broadcast: false,
                ttl: super::TTL,
                tos: 0,
            }),
        })
    }

    pub fn local(&self) -> Addr {
        self.inner.lock().local
    }

    pub fn remote(&self) -> Option<Addr> {
        self.inner.lock().remote
    }

    pub fn set_rcv_buf(&self, bytes: usize) {
        self.inner.lock().rcv_buf = bytes.clamp(4096, super::tcp::BUF_MAX);
    }

    pub fn rcv_buf(&self) -> usize {
        self.inner.lock().rcv_buf
    }

    pub fn set_broadcast(&self, on: bool) {
        self.inner.lock().broadcast = on;
    }

    /// The time to live and the type of service of what it sends.
    pub fn set_ttl(&self, ttl: u8) {
        self.inner.lock().ttl = ttl;
    }

    pub fn set_tos(&self, tos: u8) {
        self.inner.lock().tos = tos;
    }

    pub fn set_reuse(&self, on: bool) {
        self.reuse.store(on, Ordering::Relaxed);
    }

    pub fn reuse(&self) -> bool {
        self.reuse.load(Ordering::Relaxed)
    }

    pub fn bind(self: &Arc<Self>, addr: Ip4, port: u16) -> Result<(), Errno> {
        let asked = port != 0;
        if addr != ANY && addr != [255; 4] && !super::is_local(addr) {
            return Err(Errno::EADDRNOTAVAIL);
        }
        let mut inner = self.inner.lock();
        if inner.bound {
            return Err(Errno::EINVAL);
        }
        let mut socks = SOCKS.lock();
        let port = if port == 0 {
            let mut seed = [0u8; 2];
            crate::random::fill(&mut seed);
            let start = u32::from(u16::from_le_bytes(seed));
            (0..28232u32)
                .map(|i| (32768 + (start + i) % 28232) as u16)
                .find(|p| !socks.contains_key(p))
                .ok_or(Errno::EADDRINUSE)?
        } else if socks
            .get(&port)
            .is_some_and(|held| !(self.reuse() && held.iter().all(|s| s.reuse())))
        {
            return Err(Errno::EADDRINUSE);
        } else {
            port
        };
        socks.entry(port).or_default().push(self.clone());
        inner.local = (addr, port);
        inner.bound = true;
        // A port the program chose is one others are to know; one it was
        // given, or on the loopback, is for its own use.
        if asked && addr[0] != 127 {
            jk_hal::serving(true, port);
        }
        Ok(())
    }

    fn bound(self: &Arc<Self>) -> Result<(), Errno> {
        if self.inner.lock().bound {
            return Ok(());
        }
        match self.bind(ANY, 0) {
            // Another thread bound it meanwhile.
            Err(Errno::EINVAL) => Ok(()),
            other => other,
        }
    }

    /// Fixes the peer: datagrams go to it and only its datagrams arrive.
    pub fn connect(self: &Arc<Self>, addr: Ip4, port: u16) -> Result<(), Errno> {
        let route = super::route(addr, ANY)?;
        if super::is_broadcast(addr) && !self.inner.lock().broadcast {
            return Err(Errno::EACCES);
        }
        self.bound()?;
        let mut inner = self.inner.lock();
        if inner.local.0 == ANY {
            inner.local.0 = route.src;
        }
        inner.remote = Some((if addr == ANY { super::LOCALHOST } else { addr }, port));
        Ok(())
    }

    pub fn disconnect(&self) {
        self.inner.lock().remote = None;
    }

    pub fn send(
        self: &Arc<Self>,
        to: Option<Addr>,
        going: Going,
        io: &mut UserIo,
    ) -> Result<usize, Errno> {
        let len = io.remaining();
        if len > MAX {
            return Err(Errno::EMSGSIZE);
        }
        self.bound()?;
        let (local, remote, broadcast, ttl, tos) = {
            let inner = self.inner.lock();
            (
                inner.local,
                inner.remote,
                inner.broadcast,
                inner.ttl,
                inner.tos,
            )
        };
        let to = to.or(remote).ok_or(Errno::EDESTADDRREQ)?;
        if super::is_broadcast(to.0) && !broadcast {
            // As on Linux: who means to reach everybody says so.
            return Err(Errno::EACCES);
        }
        if going.from.is_some_and(|from| !super::is_local(from)) {
            return Err(Errno::ENETUNREACH);
        }
        let mut route = super::route(to.0, going.from.unwrap_or(local.0))?;
        route.ttl = going.ttl.unwrap_or(ttl);
        route.tos = going.tos.unwrap_or(tos);
        if 20 + UDP_LEN + len > route.mtu {
            return Err(Errno::EMSGSIZE);
        }
        let mut head = vec![0u8; L4 + UDP_LEN + len];
        if io.take(&mut head[L4 + UDP_LEN..])? != len {
            return Err(Errno::EFAULT);
        }
        let pseudo = Sum::new()
            .pseudo(route.src, to.0, PROTO_UDP, UDP_LEN + len)
            .fold();
        Udp {
            src: local.1,
            dst: to.1,
            len: UDP_LEN + len,
            checksum: pseudo,
        }
        .write(&mut head[L4..]);
        let p = Packet {
            head,
            body: Bytes::new(),
            gso: 0,
            csum: Some((L4 as u16, 6)),
        };
        super::send_ip(&route, to.0, PROTO_UDP, p);
        Ok(len)
    }

    /// Reads one datagram: what of it fits `io`.
    pub fn recv(
        &self,
        io: &mut UserIo,
        nonblock: bool,
        peek: bool,
        deadline: Option<u64>,
    ) -> Result<Datagram, Errno> {
        loop {
            let taken = {
                let mut inner = self.inner.lock();
                if peek {
                    inner.queue.front().cloned()
                } else {
                    let taken = inner.queue.pop_front();
                    if let Some(taken) = &taken {
                        inner.queued -= taken.data.len();
                    }
                    taken
                }
            };
            if let Some(Queued { from, came, data }) = taken {
                let n = data.len().min(io.remaining());
                io.put(&data[..n])?;
                return Ok(Datagram {
                    copied: n,
                    from,
                    came,
                    len: data.len(),
                });
            }
            if self.inner.lock().shut_rd {
                return Ok(Datagram {
                    copied: 0,
                    from: (ANY, 0),
                    came: Came::default(),
                    len: 0,
                });
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            wait_result(self.hub.wait(deadline, || {
                let inner = self.inner.lock();
                !inner.queue.is_empty() || inner.shut_rd
            }))?;
        }
    }

    /// Bytes of the next datagram.
    pub fn readable(&self) -> usize {
        self.inner.lock().queue.front().map_or(0, |d| d.data.len())
    }

    pub fn shutdown(&self, read: bool) {
        if read {
            self.inner.lock().shut_rd = true;
            self.hub.notify();
        }
    }

    pub fn close(self: &Arc<Self>) {
        let inner = self.inner.lock();
        if inner.bound {
            let mut socks = SOCKS.lock();
            if let Some(held) = socks.get_mut(&inner.local.1) {
                held.retain(|s| !Arc::ptr_eq(s, self));
                if held.is_empty() {
                    socks.remove(&inner.local.1);
                }
            }
        }
    }

    pub fn poll(&self) -> Events {
        let inner = self.inner.lock();
        let mut events = POLLOUT | POLLWRNORM;
        if !inner.queue.is_empty() || inner.shut_rd {
            events |= POLLIN | POLLRDNORM;
        }
        events
    }
}

/// A datagram arrived, by the interface `interface`.
pub fn input(ip: &Ipv4, interface: u32, h: &Udp, data: Bytes) {
    let (src, dst) = (ip.src, ip.dst);
    let Some(held) = SOCKS.lock().get(&h.dst).cloned() else {
        return;
    };
    let from = (src, h.src);
    // The socket connected to the sender, else the first that takes
    // anyone's.
    let mut best: Option<(bool, &Arc<UdpSock>)> = None;
    for sock in &held {
        let inner = sock.inner.lock();
        let for_it = inner.local.0 == ANY || inner.local.0 == dst || dst == [255; 4];
        let connected = inner.remote == Some(from);
        if for_it
            && (connected || inner.remote.is_none())
            && best.is_none_or(|(c, _)| !c && connected)
        {
            best = Some((connected, sock));
        }
    }
    let Some((_, sock)) = best else {
        return;
    };
    {
        let mut inner = sock.inner.lock();
        if inner.shut_rd || inner.queued + data.len() > inner.rcv_buf {
            return;
        }
        let mut copy = vec![0u8; data.len()];
        data.peek(&mut copy);
        inner.queued += copy.len();
        inner.queue.push_back(Queued {
            from,
            came: Came {
                to: dst,
                interface,
                ttl: ip.ttl,
                tos: ip.tos,
            },
            data: copy,
        });
    }
    sock.hub.notify();
}
