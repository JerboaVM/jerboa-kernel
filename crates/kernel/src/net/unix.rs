//! Unix sockets: the sockets that never leave the machine.
//!
//! A stream is bytes, a datagram and a sequenced packet are messages; in
//! all three what is written is copied once into the receiver's queue and
//! once out of it. What a descriptor refers to is a [`UnixSock`]; what
//! peers, listeners and the table of names hold is its [`Core`], which
//! outlives the descriptor for as long as somebody still points at it and
//! says then that it is closed.
//!
//! A name is a file of the disk (an inode of kind socket, made by `bind`),
//! or an abstract name, which is nowhere but in the table here.
//!
//! No two locks of two sockets are ever held together.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU64, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::{S_IFSOCK, Stat};
use jk_hal::sync::SpinLock;
use jk_hal::time::now_ns;

use super::socket::{MSG_DONTWAIT, MSG_NOSIGNAL, MSG_PEEK, MSG_WAITALL};
use crate::fs::{
    Events, File, POLLHUP, POLLIN, POLLOUT, POLLRDHUP, POLLRDNORM, POLLWRNORM, PollHub, wait_result,
};
use crate::signal::{self, SIGPIPE, SigInfo};
use crate::uaccess::{self, UserIo};

/// Bytes a socket holds unread before who writes to it waits.
const CAPACITY: usize = 256 * 1024;
/// The largest message.
const MESSAGE_MAX: usize = 128 * 1024;
/// The most a stream copies in for one step of a write.
const STEP: usize = 64 * 1024;
/// Connections a listener holds unaccepted, whatever it asks for.
const BACKLOG_MAX: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Stream,
    Dgram,
    SeqPacket,
}

/// What a socket is found by.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Name {
    /// A name that is no file: the bytes after the first, which is zero.
    Abstract(Vec<u8>),
    /// A file of kind socket: the volume and the inode.
    Node(u64, u32),
    /// A path, on a machine without a disk to keep the file in.
    Path(Vec<u8>),
}

/// The address a socket was bound to, as the application wrote it: what
/// `getsockname` and the receiver of its datagrams are told.
pub type Addr = Arc<Vec<u8>>;

static NAMES: SpinLock<BTreeMap<Name, Arc<Core>>> = SpinLock::new(BTreeMap::new());

struct Msg {
    from: Option<Addr>,
    data: Vec<u8>,
    /// Bytes of `data` already read, in a stream.
    off: usize,
}

struct Listen {
    backlog: usize,
    queue: VecDeque<Arc<Core>>,
}

struct Inner {
    addr: Option<Addr>,
    name: Option<Name>,
    listen: Option<Listen>,
    peer: Option<Arc<Core>>,
    /// No descriptor refers to it any more.
    closed: bool,
    /// A stream or a sequence of packets that was connected, even if the
    /// peer is gone since.
    connected: bool,
    rx: VecDeque<Msg>,
    rx_bytes: usize,
    /// Nothing more will arrive: the peer closed or shut its writing.
    eof: bool,
    peer_gone: bool,
    shut_rd: bool,
    shut_wr: bool,
}

struct Core {
    kind: Kind,
    hub: PollHub,
    inner: SpinLock<Inner>,
}

pub struct UnixSock {
    pub kind: Kind,
    core: Arc<Core>,
    /// How long a read and a write wait, in nanoseconds; 0 for ever.
    pub rcv_timeout: AtomicU64,
    pub snd_timeout: AtomicU64,
}

/// What a read brought.
pub struct Read {
    pub copied: usize,
    /// The message's real length.
    pub len: usize,
    pub from: Option<Addr>,
}

impl Core {
    fn new(kind: Kind) -> Arc<Core> {
        Arc::new(Core {
            kind,
            hub: PollHub::new(),
            inner: SpinLock::new(Inner {
                addr: None,
                name: None,
                listen: None,
                peer: None,
                closed: false,
                connected: false,
                rx: VecDeque::new(),
                rx_bytes: 0,
                eof: false,
                peer_gone: false,
                shut_rd: false,
                shut_wr: false,
            }),
        })
    }

    fn addr(&self) -> Option<Addr> {
        self.inner.lock().addr.clone()
    }

    /// The last descriptor is gone: the name is free, the peer is told,
    /// and the connections nobody accepted end.
    fn close(self: &Arc<Core>) {
        let (name, peer, pending) = {
            let mut inner = self.inner.lock();
            inner.closed = true;
            inner.rx.clear();
            inner.rx_bytes = 0;
            (
                inner.name.take(),
                inner.peer.take(),
                inner.listen.take().map(|l| l.queue),
            )
        };
        if let Some(name) = name {
            let mut names = NAMES.lock();
            // Unless another socket took the name since.
            if names.get(&name).is_some_and(|c| Arc::ptr_eq(c, self)) {
                names.remove(&name);
            }
        }
        if let Some(peer) = peer {
            // A datagram socket's peer is whom it writes to, and that one
            // may never have heard of it.
            if self.kind != Kind::Dgram {
                let mut inner = peer.inner.lock();
                inner.eof = true;
                inner.peer_gone = true;
            }
            peer.hub.notify();
        }
        // Who waits to write here, or to connect.
        self.hub.notify();
        for end in pending.into_iter().flatten() {
            end.close();
        }
    }
}

impl UnixSock {
    fn wrap(core: Arc<Core>) -> Arc<UnixSock> {
        Arc::new(UnixSock {
            kind: core.kind,
            core,
            rcv_timeout: AtomicU64::new(0),
            snd_timeout: AtomicU64::new(0),
        })
    }

    pub fn new(kind: Kind) -> Arc<UnixSock> {
        Self::wrap(Core::new(kind))
    }

    /// Two sockets connected to each other.
    pub fn pair(kind: Kind) -> (Arc<UnixSock>, Arc<UnixSock>) {
        let (a, b) = (Core::new(kind), Core::new(kind));
        for (one, other) in [(&a, &b), (&b, &a)] {
            let mut inner = one.inner.lock();
            inner.peer = Some(other.clone());
            inner.connected = true;
        }
        (Self::wrap(a), Self::wrap(b))
    }

    pub fn is_bound(&self) -> bool {
        self.core.inner.lock().name.is_some()
    }

    pub fn is_listening(&self) -> bool {
        self.core.inner.lock().listen.is_some()
    }

    pub fn local(&self) -> Option<Addr> {
        self.core.inner.lock().addr.clone()
    }

    fn peer(&self) -> Option<Arc<Core>> {
        self.core.inner.lock().peer.clone()
    }

    /// The peer's address, or `None` for a peer without a name.
    pub fn remote(&self) -> Result<Option<Addr>, Errno> {
        let (peer, connected) = {
            let inner = self.core.inner.lock();
            (inner.peer.clone(), inner.connected)
        };
        match peer {
            Some(peer) => Ok(peer.addr()),
            None if connected => Ok(None),
            None => Err(Errno::ENOTCONN),
        }
    }

    /// Gives the socket its name. The caller has made the file, for a
    /// name that is one.
    pub fn bind(&self, name: Name, addr: Vec<u8>) -> Result<(), Errno> {
        let mut inner = self.core.inner.lock();
        if inner.name.is_some() {
            return Err(Errno::EINVAL);
        }
        let mut names = NAMES.lock();
        // A file was just made for the name, so whoever had its inode
        // before is no longer reachable; any other name is one socket's.
        if !matches!(name, Name::Node(..)) && names.contains_key(&name) {
            return Err(Errno::EADDRINUSE);
        }
        names.insert(name.clone(), self.core.clone());
        inner.name = Some(name);
        inner.addr = Some(Arc::new(addr));
        Ok(())
    }

    pub fn listen(&self, backlog: usize) -> Result<(), Errno> {
        if self.kind == Kind::Dgram {
            return Err(Errno::EOPNOTSUPP);
        }
        let mut inner = self.core.inner.lock();
        if inner.name.is_none() || inner.connected {
            return Err(Errno::EINVAL);
        }
        let backlog = backlog.clamp(1, BACKLOG_MAX);
        match &mut inner.listen {
            Some(listen) => listen.backlog = backlog,
            None => {
                inner.listen = Some(Listen {
                    backlog,
                    queue: VecDeque::new(),
                });
            }
        }
        Ok(())
    }

    fn find(name: &Name) -> Result<Arc<Core>, Errno> {
        NAMES.lock().get(name).cloned().ok_or(Errno::ECONNREFUSED)
    }

    /// Connects to the socket called `name`. A stream is connected as
    /// soon as the listener has room for it: nobody waits for `accept`.
    pub fn connect(&self, name: &Name, nonblock: bool) -> Result<(), Errno> {
        let target = Self::find(name)?;
        if target.kind != self.kind {
            return Err(Errno::EPROTOTYPE);
        }
        if self.kind == Kind::Dgram {
            self.core.inner.lock().peer = Some(target);
            return Ok(());
        }
        {
            let inner = self.core.inner.lock();
            if inner.connected {
                return Err(Errno::EISCONN);
            }
            if inner.listen.is_some() {
                return Err(Errno::EINVAL);
            }
        }
        let deadline = deadline(&self.snd_timeout);
        // The listener's end of the connection.
        let end = Core::new(self.kind);
        {
            let addr = target.addr();
            let mut inner = end.inner.lock();
            inner.peer = Some(self.core.clone());
            inner.connected = true;
            inner.addr = addr;
        }
        loop {
            {
                let mut inner = target.inner.lock();
                let Some(listen) = &mut inner.listen else {
                    return Err(Errno::ECONNREFUSED);
                };
                if listen.queue.len() < listen.backlog {
                    listen.queue.push_back(end.clone());
                    drop(inner);
                    let mut inner = self.core.inner.lock();
                    inner.peer = Some(end);
                    inner.connected = true;
                    break;
                }
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            wait_result(target.hub.wait(deadline, || {
                let inner = target.inner.lock();
                inner
                    .listen
                    .as_ref()
                    .is_none_or(|l| l.queue.len() < l.backlog)
            }))?;
        }
        target.hub.notify();
        Ok(())
    }

    /// Forgets the peer of a datagram socket.
    pub fn disconnect(&self) -> Result<(), Errno> {
        if self.kind != Kind::Dgram {
            return Err(Errno::EAFNOSUPPORT);
        }
        self.core.inner.lock().peer = None;
        Ok(())
    }

    pub fn accept(&self, nonblock: bool) -> Result<Arc<UnixSock>, Errno> {
        let deadline = deadline(&self.rcv_timeout);
        loop {
            {
                let mut inner = self.core.inner.lock();
                let Some(listen) = &mut inner.listen else {
                    return Err(Errno::EINVAL);
                };
                if let Some(end) = listen.queue.pop_front() {
                    drop(inner);
                    // Who waits to connect has room now.
                    self.core.hub.notify();
                    return Ok(Self::wrap(end));
                }
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            wait_result(self.core.hub.wait(deadline, || {
                let inner = self.core.inner.lock();
                inner.listen.as_ref().is_none_or(|l| !l.queue.is_empty())
            }))?;
        }
    }

    /// Whom a write goes to.
    fn target(&self, to: Option<&Name>) -> Result<Arc<Core>, Errno> {
        let (peer, connected, shut) = {
            let inner = self.core.inner.lock();
            (inner.peer.clone(), inner.connected, inner.shut_wr)
        };
        if shut {
            return Err(Errno::EPIPE);
        }
        if self.kind != Kind::Dgram {
            if to.is_some() && connected {
                return Err(Errno::EISCONN);
            }
            return match peer {
                Some(peer) => Ok(peer),
                None if connected => Err(Errno::EPIPE),
                None => Err(Errno::ENOTCONN),
            };
        }
        match (to, peer) {
            (Some(name), _) => {
                let target = Self::find(name)?;
                if target.kind == Kind::Dgram {
                    Ok(target)
                } else {
                    Err(Errno::EPROTOTYPE)
                }
            }
            (None, Some(peer)) => Ok(peer),
            (None, None) => Err(Errno::ENOTCONN),
        }
    }

    /// Whether `target` takes `len` more bytes now. An empty queue takes
    /// a message of any size.
    fn room(target: &Core, len: usize) -> Result<usize, Errno> {
        let inner = target.inner.lock();
        if inner.closed && target.kind == Kind::Dgram {
            return Err(Errno::ECONNREFUSED);
        }
        if inner.closed || inner.shut_rd {
            return Err(Errno::EPIPE);
        }
        if inner.rx_bytes == 0 {
            return Ok(CAPACITY.max(len));
        }
        Ok(CAPACITY.saturating_sub(inner.rx_bytes))
    }

    pub fn send(
        &self,
        io: &mut UserIo,
        to: Option<&Name>,
        flags: u32,
        nonblock: bool,
    ) -> Result<usize, Errno> {
        let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
        let result = self.send_inner(io, to, nonblock);
        if result == Err(Errno::EPIPE) && flags & MSG_NOSIGNAL == 0 && self.kind != Kind::Dgram {
            signal::send_thread(&crate::sched::current(), SigInfo::kernel(SIGPIPE));
        }
        result
    }

    fn send_inner(
        &self,
        io: &mut UserIo,
        to: Option<&Name>,
        nonblock: bool,
    ) -> Result<usize, Errno> {
        let stream = self.kind == Kind::Stream;
        let total = io.remaining();
        if !stream && total > MESSAGE_MAX {
            return Err(Errno::EMSGSIZE);
        }
        let target = self.target(to)?;
        let from = if stream { None } else { self.local() };
        let deadline = deadline(&self.snd_timeout);
        let mut sent = 0;
        loop {
            let want = io.remaining();
            let room = Self::room(&target, want);
            let room = match room {
                Ok(room) => room,
                // What was written before the reader left was written.
                Err(_) if sent > 0 => return Ok(sent),
                Err(e) => return Err(e),
            };
            let fits = if stream { room > 0 } else { room >= want };
            if !fits {
                if sent > 0 && nonblock {
                    return Ok(sent);
                }
                if nonblock {
                    return Err(Errno::EAGAIN);
                }
                // Who reads says so on its own hub.
                let wake = target.hub.wait(deadline, || {
                    Self::room(&target, want)
                        .map_or(true, |room| if stream { room > 0 } else { room >= want })
                });
                match wait_result(wake) {
                    Ok(()) => continue,
                    Err(_) if sent > 0 => return Ok(sent),
                    Err(e) => return Err(e),
                }
            }
            let n = if stream {
                want.min(room).min(STEP)
            } else {
                want
            };
            let mut data = vec![0u8; n];
            if io.take(&mut data)? != n {
                return Err(Errno::EFAULT);
            }
            {
                let mut inner = target.inner.lock();
                if inner.closed || inner.shut_rd {
                    return if sent > 0 {
                        Ok(sent)
                    } else {
                        Err(Errno::EPIPE)
                    };
                }
                inner.rx_bytes += n;
                inner.rx.push_back(Msg {
                    from: from.clone(),
                    data,
                    off: 0,
                });
            }
            target.hub.notify();
            sent += n;
            if !stream || io.remaining() == 0 {
                return Ok(sent);
            }
        }
    }

    pub fn recv(&self, io: &mut UserIo, flags: u32, nonblock: bool) -> Result<Read, Errno> {
        let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
        let peek = flags & MSG_PEEK != 0;
        let stream = self.kind == Kind::Stream;
        let all = stream && flags & MSG_WAITALL != 0 && !nonblock && !peek;
        let deadline = deadline(&self.rcv_timeout);
        let mut read = Read {
            copied: 0,
            len: 0,
            from: None,
        };
        loop {
            let want = io.remaining();
            if stream && want == 0 {
                return Ok(read);
            }
            // The next message leaves the queue while it is copied: the
            // copy can fault and can sleep, and the lock allows neither.
            let taken = {
                let mut inner = self.core.inner.lock();
                if peek {
                    inner.rx.front().map(|m| {
                        let end = if stream {
                            m.data.len().min(m.off + want)
                        } else {
                            m.data.len()
                        };
                        Msg {
                            from: m.from.clone(),
                            data: m.data[m.off..end].to_vec(),
                            off: 0,
                        }
                    })
                } else {
                    let taken = inner.rx.pop_front();
                    if let Some(m) = &taken {
                        inner.rx_bytes -= m.data.len() - m.off;
                    }
                    taken
                }
            };
            if let Some(mut m) = taken {
                let rest = &m.data[m.off..];
                let n = rest.len().min(want);
                if let Err(e) = io.put(&rest[..n]) {
                    if !peek {
                        self.give_back(m);
                    }
                    return Err(e);
                }
                read.copied += n;
                if stream {
                    read.len = read.copied;
                    m.off += n;
                    if !peek && m.off < m.data.len() {
                        self.give_back(m);
                    }
                } else {
                    read.len = rest.len();
                    read.from = m.from.clone();
                }
                if !peek {
                    self.consumed();
                }
                if stream && all && io.remaining() > 0 {
                    continue;
                }
                return Ok(read);
            }
            {
                let inner = self.core.inner.lock();
                if !inner.rx.is_empty() {
                    continue;
                }
                let over = inner.shut_rd || (inner.eof && self.kind != Kind::Dgram);
                if over || read.copied > 0 {
                    return Ok(read);
                }
                if self.kind != Kind::Dgram && !inner.connected {
                    return Err(Errno::ENOTCONN);
                }
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            let wake = self.core.hub.wait(deadline, || {
                let inner = self.core.inner.lock();
                !inner.rx.is_empty() || inner.shut_rd || (inner.eof && self.kind != Kind::Dgram)
            });
            match wait_result(wake) {
                Ok(()) => {}
                Err(_) if read.copied > 0 => return Ok(read),
                Err(e) => return Err(e),
            }
        }
    }

    /// Puts back the part of a message that was not read.
    fn give_back(&self, m: Msg) {
        let mut inner = self.core.inner.lock();
        inner.rx_bytes += m.data.len() - m.off;
        inner.rx.push_front(m);
    }

    /// There is room again: whoever waits to write is told, on this
    /// socket's hub if it is blocked and on its own if it polls.
    fn consumed(&self) {
        self.core.hub.notify();
        if let Some(peer) = self.peer() {
            peer.hub.notify();
        }
    }

    /// Bytes that can be read now: of the next message, for messages.
    pub fn readable(&self) -> usize {
        let inner = self.core.inner.lock();
        if self.kind == Kind::Stream {
            inner.rx_bytes
        } else {
            inner.rx.front().map_or(0, |m| m.data.len())
        }
    }

    pub fn shutdown(&self, read: bool, write: bool) -> Result<(), Errno> {
        let peer = {
            let mut inner = self.core.inner.lock();
            if self.kind != Kind::Dgram && !inner.connected {
                return Err(Errno::ENOTCONN);
            }
            inner.shut_rd |= read;
            inner.shut_wr |= write;
            inner.peer.clone()
        };
        if let Some(peer) = peer {
            if write && self.kind != Kind::Dgram {
                peer.inner.lock().eof = true;
            }
            peer.hub.notify();
        }
        self.core.hub.notify();
        Ok(())
    }

    fn events(&self) -> Events {
        let (mut events, peer, connected, listening) = {
            let inner = self.core.inner.lock();
            let mut events = 0;
            let waiting = inner.listen.as_ref().is_some_and(|l| !l.queue.is_empty());
            let over = self.kind != Kind::Dgram && inner.eof;
            if !inner.rx.is_empty() || inner.shut_rd || over || waiting {
                events |= POLLIN | POLLRDNORM;
            }
            if over || inner.shut_rd {
                events |= POLLRDHUP;
            }
            if inner.peer_gone && self.kind != Kind::Dgram {
                events |= POLLHUP;
            }
            (
                events,
                inner.peer.clone(),
                inner.connected,
                inner.listen.is_some(),
            )
        };
        let writable = match peer {
            _ if listening => false,
            // With no room it waits; with a peer that is gone it fails,
            // and does not wait either.
            Some(peer) => Self::room(&peer, 1).map_or(true, |room| room > 0),
            // A write would fail at once, or go to a name.
            None => self.kind == Kind::Dgram || connected,
        };
        if writable {
            events |= POLLOUT | POLLWRNORM;
        }
        events
    }
}

fn deadline(timeout: &AtomicU64) -> Option<u64> {
    let timeout = timeout.load(Ordering::Relaxed);
    (timeout != 0).then(|| now_ns().saturating_add(timeout))
}

impl File for UnixSock {
    fn read(&self, io: &mut UserIo, nonblock: bool) -> Result<usize, Errno> {
        self.recv(io, 0, nonblock).map(|r| r.copied)
    }

    fn write(&self, io: &mut UserIo, nonblock: bool) -> Result<usize, Errno> {
        self.send(io, None, 0, nonblock)
    }

    fn poll(&self) -> Events {
        self.events()
    }

    fn hub(&self) -> Option<&PollHub> {
        Some(&self.core.hub)
    }

    fn ioctl(&self, cmd: usize, arg: usize) -> Result<usize, Errno> {
        const FIONREAD: usize = 0x541b;
        const TIOCOUTQ: usize = 0x5411;
        let value = match cmd {
            FIONREAD => self.readable(),
            // What the peer has not read yet.
            TIOCOUTQ => self.peer().map_or(0, |p| p.inner.lock().rx_bytes),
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

impl Drop for UnixSock {
    fn drop(&mut self) {
        self.core.close();
    }
}
