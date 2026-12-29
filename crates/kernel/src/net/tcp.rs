//! TCP sockets: the machine of `jk_core::net::tcp` with the data it
//! moves, the tables that find it and the threads that wait on it.
//!
//! A connection has one lock, held while a segment is looked at or data
//! is queued and never across a copy to or from the application. The
//! order of locks is: a connection, then anything else here (the tables,
//! the timers, the card). Two connections are never locked at once.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::net::tcp::{Config, Error, Info, Keepalive, State, Tcb, reset_for};
use jk_core::net::wire::{Ip4, PROTO_TCP, SYN, Sum, TCP_LEN, Tcp};
use jk_hal::addr::PAGE_SIZE;
use jk_hal::sync::SpinLock;
use jk_hal::time::now_ns;

use super::buf::{Bytes, Chunk};
use super::{ANY, L4, Route, Via};
use crate::dev::net::Packet;
use crate::fs::{
    Events, POLLERR, POLLHUP, POLLIN, POLLOUT, POLLRDHUP, POLLRDNORM, POLLWRNORM, PollHub,
    wait_result,
};
use crate::mm::frames::Frame;
use crate::sched::wait::Wake;
use crate::sync::Mutex;
use crate::uaccess::UserIo;

type Addr = (Ip4, u16);
type Key = (Addr, Addr);

/// Bytes a socket holds each way unless told otherwise.
pub const BUF_DEFAULT: usize = 1 << 20;
pub const BUF_MAX: usize = 8 << 20;
const BUF_MIN: usize = 4096;
/// The most data one segment carries when the card cuts it to size: what
/// an IPv4 packet holds, less the longest headers.
const GSO_MAX: usize = 65535 - 20 - 60;
/// Bytes copied to or from the application between two looks at the
/// connection.
const COPY_MAX: usize = 256 * 1024;
const BACKLOG_MAX: usize = 4096;
const SECOND: u64 = 1_000_000_000;

static CONNS: SpinLock<BTreeMap<Key, Arc<TcpSock>>> = SpinLock::new(BTreeMap::new());
static LISTENERS: SpinLock<BTreeMap<u16, Arc<TcpSock>>> = SpinLock::new(BTreeMap::new());
/// Ports taken by `bind`, with how many sockets hold each.
static PORTS: SpinLock<BTreeMap<u16, u32>> = SpinLock::new(BTreeMap::new());
static TIMERS: SpinLock<BTreeMap<(u64, usize), Weak<TcpSock>>> = SpinLock::new(BTreeMap::new());
/// Connections with data to send that the card had no room for.
static BLOCKED: SpinLock<Vec<Weak<TcpSock>>> = SpinLock::new(Vec::new());
static NEXT_TIMER: AtomicU64 = AtomicU64::new(u64::MAX);

fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    crate::random::fill(&mut b);
    u32::from_le_bytes(b)
}

struct Listen {
    backlog: usize,
    /// Connections set up and not yet accepted.
    queue: VecDeque<Arc<TcpSock>>,
    /// Those, and the ones still being set up.
    pending: usize,
}

/// What the application chose, kept for the connection to come.
#[derive(Clone, Copy)]
pub struct Options {
    pub nodelay: bool,
    pub keepalive: bool,
    pub keep_idle: u64,
    pub keep_interval: u64,
    pub keep_count: u32,
    pub snd_buf: usize,
    pub rcv_buf: usize,
    pub reuse: bool,
    /// Seconds a close waits for the data to go; `Some(0)` resets.
    pub linger: Option<u32>,
    /// Small writes wait for more (`TCP_CORK`), whatever `nodelay` says.
    pub cork: bool,
    /// Milliseconds what was sent may go unanswered; 0 for as long as
    /// the tries last.
    pub user_timeout: u32,
    pub syn_retries: u32,
    /// The most data a segment may carry, if the application said; for
    /// connections made after that.
    pub mss: Option<u16>,
    pub ttl: u8,
    pub tos: u8,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            nodelay: false,
            keepalive: false,
            keep_idle: 7200,
            keep_interval: 75,
            keep_count: 9,
            snd_buf: BUF_DEFAULT,
            rcv_buf: BUF_DEFAULT,
            reuse: false,
            linger: None,
            cork: false,
            user_timeout: 0,
            syn_retries: 6,
            mss: None,
            ttl: super::TTL,
            tos: 0,
        }
    }
}

impl Options {
    fn keepalive(&self) -> Option<Keepalive> {
        self.keepalive.then_some(Keepalive {
            idle: self.keep_idle * SECOND,
            interval: self.keep_interval * SECOND,
            count: self.keep_count,
        })
    }

    /// Makes a connection follow them.
    fn apply(&self, tcb: &mut Tcb<Bytes>, route: &mut Route) {
        tcb.set_nodelay(self.nodelay && !self.cork);
        tcb.set_keepalive(self.keepalive());
        tcb.set_user_timeout(
            (self.user_timeout != 0).then(|| u64::from(self.user_timeout) * 1_000_000),
        );
        tcb.set_syn_retries(self.syn_retries);
        route.ttl = self.ttl;
        route.tos = self.tos;
    }
}

struct Inner {
    local: Addr,
    remote: Addr,
    /// Holds a count in [`PORTS`].
    bound: bool,
    /// Bound as an IPv6-only socket: it has an address to report and no
    /// packet can reach it, so it takes no port from the IPv4 sockets.
    apart: bool,
    tcb: Option<Tcb<Bytes>>,
    route: Option<Route>,
    /// Written and not acknowledged.
    snd: Bytes,
    /// Received and not read.
    rcv: Bytes,
    listen: Option<Listen>,
    /// The listener, until the connection is accepted.
    parent: Option<Weak<TcpSock>>,
    timer: Option<(u64, usize)>,
    /// What `SO_ERROR` reports, once.
    err: Option<Errno>,
    /// The connection ended by an error: writes fail from then on.
    broken: bool,
    shut_rd: bool,
    blocked: bool,
    in_table: bool,
    opts: Options,
}

pub struct TcpSock {
    pub hub: Arc<PollHub>,
    inner: SpinLock<Inner>,
    /// One writer and one reader at a time: each leaves the connection
    /// unlocked while it copies.
    sending: Mutex<()>,
    receiving: Mutex<()>,
}

/// What to do once the connection is unlocked.
#[derive(Default)]
struct After {
    notify: bool,
    /// The connection is set up: its listener is told.
    established: bool,
    /// It ended before anyone accepted it.
    orphaned: Option<Weak<TcpSock>>,
}

impl TcpSock {
    pub fn new() -> Arc<TcpSock> {
        Self::with(Options::default())
    }

    fn with(opts: Options) -> Arc<TcpSock> {
        Arc::new(TcpSock {
            hub: Arc::new(PollHub::new()),
            inner: SpinLock::new(Inner {
                local: (ANY, 0),
                remote: (ANY, 0),
                bound: false,
                apart: false,
                tcb: None,
                route: None,
                snd: Bytes::new(),
                rcv: Bytes::new(),
                listen: None,
                parent: None,
                timer: None,
                err: None,
                broken: false,
                shut_rd: false,
                blocked: false,
                in_table: false,
                opts,
            }),
            sending: Mutex::new(()),
            receiving: Mutex::new(()),
        })
    }

    fn id(self: &Arc<Self>) -> usize {
        Arc::as_ptr(self) as usize
    }

    pub fn local(&self) -> Addr {
        self.inner.lock().local
    }

    pub fn remote(&self) -> Option<Addr> {
        let inner = self.inner.lock();
        inner
            .tcb
            .as_ref()
            .is_some_and(|t| t.connected())
            .then_some(inner.remote)
    }

    pub fn options(&self) -> Options {
        self.inner.lock().opts
    }

    pub fn is_listening(&self) -> bool {
        self.inner.lock().listen.is_some()
    }

    /// Changes the options; a connection in progress follows.
    pub fn set_options(self: &Arc<Self>, change: impl FnOnce(&mut Options)) {
        let after = {
            let mut inner = self.inner.lock();
            change(&mut inner.opts);
            inner.opts.snd_buf = inner.opts.snd_buf.clamp(BUF_MIN, BUF_MAX);
            inner.opts.rcv_buf = inner.opts.rcv_buf.clamp(BUF_MIN, BUF_MAX);
            let opts = inner.opts;
            let Inner { tcb, route, .. } = &mut *inner;
            if let (Some(tcb), Some(route)) = (tcb, route) {
                opts.apply(tcb, route);
                tcb.set_rcv_buf(opts.rcv_buf);
            }
            self.pump(&mut inner)
        };
        self.finish(after);
    }

    /// The error waiting to be reported, taken.
    pub fn take_error(&self) -> Option<Errno> {
        self.inner.lock().err.take()
    }

    pub fn mss(&self) -> usize {
        self.inner.lock().tcb.as_ref().map_or(536, |t| t.mss())
    }

    /// The largest packet the way to the peer takes, once there is one.
    pub fn mtu(&self) -> Option<usize> {
        self.inner.lock().route.map(|r| r.mtu)
    }

    /// What `TCP_INFO` reads: a listener, a connection, or a socket that
    /// is neither yet.
    pub fn info(&self) -> Info {
        let inner = self.inner.lock();
        if inner.listen.is_some() {
            return Info::default();
        }
        inner.tcb.as_ref().map_or(
            Info {
                state: Some(State::Closed),
                ..Info::default()
            },
            |t| t.info(),
        )
    }

    pub fn bind(&self, addr: Ip4, port: u16) -> Result<(), Errno> {
        if addr != ANY && !super::is_local(addr) {
            return Err(Errno::EADDRNOTAVAIL);
        }
        let mut inner = self.inner.lock();
        if inner.bound || inner.apart || inner.tcb.is_some() {
            return Err(Errno::EINVAL);
        }
        let port = if port == 0 {
            free_port(|p| !PORTS.lock().contains_key(&p)).ok_or(Errno::EADDRINUSE)?
        } else {
            // A port somebody listens on is taken; one that is only
            // bound can be shared by who asks to.
            if LISTENERS.lock().contains_key(&port) {
                return Err(Errno::EADDRINUSE);
            }
            if !inner.opts.reuse && PORTS.lock().contains_key(&port) {
                return Err(Errno::EADDRINUSE);
            }
            port
        };
        *PORTS.lock().entry(port).or_insert(0) += 1;
        inner.local = (addr, port);
        inner.bound = true;
        Ok(())
    }

    /// Binds an IPv6-only socket to an IPv6 address. The kernel speaks
    /// IPv4 alone, so nothing will ever arrive: the socket keeps the port
    /// to report it and leaves the IPv4 one free, which is what a server
    /// that opens one socket per family counts on.
    pub fn bind_apart(&self, port: u16) -> Result<(), Errno> {
        let mut inner = self.inner.lock();
        if inner.bound || inner.apart || inner.tcb.is_some() {
            return Err(Errno::EINVAL);
        }
        let port = if port == 0 {
            free_port(|_| true).ok_or(Errno::EADDRINUSE)?
        } else {
            port
        };
        inner.local = (ANY, port);
        inner.apart = true;
        Ok(())
    }

    pub fn listen(self: &Arc<Self>, backlog: usize) -> Result<(), Errno> {
        let backlog = backlog.clamp(1, BACKLOG_MAX);
        let mut inner = self.inner.lock();
        if inner.tcb.is_some() {
            return Err(Errno::EINVAL);
        }
        if let Some(listen) = &mut inner.listen {
            listen.backlog = backlog;
            return Ok(());
        }
        if inner.apart {
            // Listening where nobody can call: accept waits for ever.
            inner.listen = Some(Listen {
                backlog,
                queue: VecDeque::new(),
                pending: 0,
            });
            return Ok(());
        }
        if !inner.bound {
            let port = free_port(|p| !PORTS.lock().contains_key(&p)).ok_or(Errno::EADDRINUSE)?;
            *PORTS.lock().entry(port).or_insert(0) += 1;
            inner.local.1 = port;
            inner.bound = true;
        }
        {
            let mut listeners = LISTENERS.lock();
            if listeners.contains_key(&inner.local.1) {
                return Err(Errno::EADDRINUSE);
            }
            listeners.insert(inner.local.1, self.clone());
        }
        inner.listen = Some(Listen {
            backlog,
            queue: VecDeque::new(),
            pending: 0,
        });
        // Not one for the program's own use, on the loopback.
        if inner.local.0[0] != 127 {
            jk_hal::serving(false, inner.local.1);
        }
        Ok(())
    }

    /// Takes a connection that is set up, waiting for one unless
    /// `nonblock`, up to `deadline`.
    pub fn accept(&self, nonblock: bool, deadline: Option<u64>) -> Result<Arc<TcpSock>, Errno> {
        loop {
            {
                let mut inner = self.inner.lock();
                let Some(listen) = &mut inner.listen else {
                    return Err(Errno::EINVAL);
                };
                if let Some(child) = listen.queue.pop_front() {
                    listen.pending -= 1;
                    drop(inner);
                    child.inner.lock().parent = None;
                    return Ok(child);
                }
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            wait_result(self.hub.wait(deadline, || {
                let inner = self.inner.lock();
                inner.listen.as_ref().is_none_or(|l| !l.queue.is_empty())
            }))?;
        }
    }

    /// Opens a connection. One that is not there by `deadline` goes on
    /// being set up, and the call answers `EINPROGRESS`.
    pub fn connect(
        self: &Arc<Self>,
        addr: Ip4,
        port: u16,
        nonblock: bool,
        deadline: Option<u64>,
    ) -> Result<(), Errno> {
        let after = {
            let mut inner = self.inner.lock();
            if inner.listen.is_some() {
                return Err(Errno::EISCONN);
            }
            match inner.tcb.as_ref().map(|t| t.state()) {
                None => {}
                Some(State::SynSent | State::SynRcvd) => {
                    if nonblock {
                        return Err(Errno::EALREADY);
                    }
                    drop(inner);
                    return self.wait_connected(deadline);
                }
                // An attempt that failed leaves the socket free to try
                // again, as on Linux.
                Some(State::Closed) if inner.broken && inner.rcv.is_empty() => {
                    inner.tcb = None;
                    inner.broken = false;
                    inner.err = None;
                }
                Some(_) => return Err(Errno::EISCONN),
            }
            if inner.apart {
                // IPv6 only, and there is no IPv6 to go out by.
                return Err(Errno::ENETUNREACH);
            }
            let mut route = super::route(addr, inner.local.0)?;
            let remote = (if addr == ANY { super::LOCALHOST } else { addr }, port);
            let local_ip = route.src;
            let local_port = if inner.bound {
                inner.local.1
            } else {
                free_port(|p| {
                    !CONNS.lock().contains_key(&((local_ip, p), remote))
                        && !LISTENERS.lock().contains_key(&p)
                })
                .ok_or(Errno::EADDRNOTAVAIL)?
            };
            let key = ((local_ip, local_port), remote);
            {
                let mut conns = CONNS.lock();
                if conns.contains_key(&key) {
                    return Err(Errno::EADDRINUSE);
                }
                conns.insert(key, self.clone());
            }
            inner.local = key.0;
            inner.remote = remote;
            inner.in_table = true;
            let mut tcb = Tcb::connect(config(&route, &inner.opts), random_u32(), now_ns());
            inner.opts.apply(&mut tcb, &mut route);
            inner.route = Some(route);
            inner.tcb = Some(tcb);
            self.pump(&mut inner)
        };
        self.finish(after);
        if nonblock {
            return Err(Errno::EINPROGRESS);
        }
        self.wait_connected(deadline)
    }

    fn wait_connected(&self, deadline: Option<u64>) -> Result<(), Errno> {
        let connecting = |inner: &Inner| {
            inner
                .tcb
                .as_ref()
                .is_some_and(|t| matches!(t.state(), State::SynSent | State::SynRcvd))
        };
        match self.hub.wait(deadline, || !connecting(&self.inner.lock())) {
            Wake::Ready => {}
            // The attempt goes on: `poll` and `SO_ERROR` say how it ends.
            Wake::Interrupted => return Err(Errno::EINTR),
            Wake::TimedOut => return Err(Errno::EINPROGRESS),
        }
        match self.inner.lock().err.take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Looks at what the machine wants sent and what became of it. Called
    /// with the connection locked, after anything that changed it.
    fn pump(self: &Arc<Self>, inner: &mut Inner) -> After {
        let mut after = After::default();
        let Inner {
            tcb: Some(tcb),
            route: Some(route),
            snd,
            local,
            remote,
            ..
        } = inner
        else {
            return after;
        };
        let now = now_ns();
        let limit = if tcb.unsent() > 0 {
            super::room(route)
        } else {
            usize::MAX
        };
        let (local, remote, route) = (*local, *remote, *route);
        let blocked = tcb.output(now, limit, &mut |o| {
            let mut head = vec![0u8; L4 + TCP_LEN + o.opts.len()];
            let tcp = Tcp {
                src: local.1,
                dst: remote.1,
                seq: o.seq,
                ack: o.ack,
                flags: o.flags,
                window: o.window,
                opts: o.opts,
            };
            tcp.write(&mut head[L4..]);
            let l4_len = head.len() - L4 + o.len;
            let pseudo = Sum::new()
                .pseudo(local.0, remote.0, PROTO_TCP, l4_len)
                .fold();
            head[L4 + 16..L4 + 18].copy_from_slice(&pseudo.to_be_bytes());
            let mut body = Bytes::new();
            snd.share(o.offset, o.len, |chunk| body.push_shared(chunk));
            let p = Packet {
                head,
                body,
                gso: if o.len > usize::from(o.mss) { o.mss } else { 0 },
                csum: Some((L4 as u16, 16)),
            };
            super::send_ip(&route, remote.0, PROTO_TCP, p);
        });
        if tcb.take_changed() {
            after.notify = true;
        }
        let state = tcb.state();
        if state == State::Closed {
            if let Some(e) = tcb.take_error() {
                inner.err = Some(match e {
                    Error::Refused => Errno::ECONNREFUSED,
                    Error::Reset => Errno::ECONNRESET,
                    Error::TimedOut => Errno::ETIMEDOUT,
                });
                inner.broken = true;
            }
            if inner.in_table {
                inner.in_table = false;
                let key = (inner.local, inner.remote);
                let mut conns = CONNS.lock();
                if conns.get(&key).is_some_and(|s| Arc::ptr_eq(s, self)) {
                    conns.remove(&key);
                }
            }
            inner.snd = Bytes::new();
            after.orphaned = inner.parent.take();
            after.notify = true;
        }
        if blocked && !inner.blocked {
            inner.blocked = true;
            BLOCKED.lock().push(Arc::downgrade(self));
        }
        // The timer follows what the machine now waits for.
        let want = inner.tcb.as_ref().and_then(|t| t.deadline());
        if want != inner.timer.map(|t| t.0) {
            let mut timers = TIMERS.lock();
            if let Some(old) = inner.timer.take() {
                timers.remove(&old);
            }
            if let Some(at) = want {
                let key = (at, self.id());
                timers.insert(key, Arc::downgrade(self));
                inner.timer = Some(key);
            }
            let next = timers.keys().next().map_or(u64::MAX, |k| k.0);
            NEXT_TIMER.store(next, Ordering::Release);
            drop(timers);
            if let Some(at) = want {
                super::timer_at(at);
            }
        }
        after
    }

    fn finish(self: &Arc<Self>, after: After) {
        if after.established {
            self.established();
        }
        if let Some(parent) = after.orphaned.and_then(|p| p.upgrade()) {
            let mut inner = parent.inner.lock();
            if let Some(listen) = &mut inner.listen {
                listen.pending = listen.pending.saturating_sub(1);
                listen.queue.retain(|c| !Arc::ptr_eq(c, self));
            }
        }
        if after.notify {
            self.hub.notify();
        }
    }

    /// The connection a listener's SYN started is set up: it joins the
    /// listener's queue.
    fn established(self: &Arc<Self>) {
        let parent = self.inner.lock().parent.as_ref().and_then(Weak::upgrade);
        let queued = parent.as_ref().is_some_and(|parent| {
            let mut inner = parent.inner.lock();
            match &mut inner.listen {
                Some(listen) => {
                    listen.queue.push_back(self.clone());
                    true
                }
                None => false,
            }
        });
        match (parent, queued) {
            (Some(parent), true) => parent.hub.notify(),
            // The listener closed meanwhile.
            _ => self.close(),
        }
    }

    /// Sends what `io` holds, waiting for room up to `deadline`. Returns
    /// how much was taken.
    pub fn send(
        self: &Arc<Self>,
        io: &mut UserIo,
        nonblock: bool,
        deadline: Option<u64>,
    ) -> Result<usize, Errno> {
        let _one = self.sending.lock();
        let mut sent = 0;
        loop {
            let (space, tail) = {
                let mut inner = self.inner.lock();
                if let Some(e) = self.send_state(&mut inner, sent)? {
                    return Ok(e);
                }
                let space = inner.opts.snd_buf.saturating_sub(inner.snd.len());
                (space, inner.snd.tail_room())
            };
            if io.remaining() == 0 {
                return Ok(sent);
            }
            if space == 0 {
                if nonblock {
                    return if sent > 0 {
                        Ok(sent)
                    } else {
                        Err(Errno::EAGAIN)
                    };
                }
                let wake = self.hub.wait(deadline, || {
                    let inner = self.inner.lock();
                    inner.broken
                        || inner.tcb.as_ref().is_none_or(|t| !t.can_send())
                        || has_room(inner.opts.snd_buf, inner.snd.len())
                });
                if let Err(e) = wait_result(wake) {
                    return if sent > 0 { Ok(sent) } else { Err(e) };
                }
                continue;
            }
            // Copy with the connection unlocked: first into what is left
            // of the last page, then into new ones.
            let mut want = io.remaining().min(space).min(COPY_MAX);
            let mut add = Bytes::new();
            let mut failed = None;
            let mut place = tail;
            while want > 0 {
                let (frame, off) = match place.take() {
                    Some(tail) => tail,
                    None => match Frame::alloc() {
                        Some(frame) => (frame, 0),
                        None => {
                            failed = Some(Errno::ENOBUFS);
                            break;
                        }
                    },
                };
                let n = want.min(PAGE_SIZE - off);
                let before = io.done();
                let result = io.take_frame(frame.addr(), off, n);
                let got = io.done() - before;
                add.push_shared(Chunk::new(frame, off, got));
                want -= got;
                if let Err(e) = result {
                    failed = Some(e);
                    break;
                }
            }
            let n = add.len();
            if n > 0 {
                let after = {
                    let mut inner = self.inner.lock();
                    if let Some(e) = self.send_state(&mut inner, sent)? {
                        return Ok(e);
                    }
                    inner.snd.append_shared(add);
                    if let Some(tcb) = &mut inner.tcb {
                        tcb.queue(n);
                    }
                    self.pump(&mut inner)
                };
                self.finish(after);
                sent += n;
            }
            if let Some(e) = failed {
                return if sent > 0 { Ok(sent) } else { Err(e) };
            }
        }
    }

    /// Whether the connection takes data. `Ok(Some(n))` ends the call
    /// with what was already sent.
    fn send_state(&self, inner: &mut Inner, sent: usize) -> Result<Option<usize>, Errno> {
        let fail = |e: Errno| if sent > 0 { Ok(Some(sent)) } else { Err(e) };
        if let Some(e) = inner.err.take() {
            return fail(e);
        }
        match &inner.tcb {
            None => fail(Errno::ENOTCONN),
            Some(_) if inner.broken => fail(Errno::EPIPE),
            Some(t) if matches!(t.state(), State::SynSent | State::SynRcvd) => fail(Errno::EAGAIN),
            Some(t) if !t.can_send() => fail(Errno::EPIPE),
            Some(_) => Ok(None),
        }
    }

    /// Whether a write would not be turned away, waiting for a
    /// connection in progress unless `nonblock`, up to `deadline`.
    pub fn wait_writable(&self, nonblock: bool, deadline: Option<u64>) -> Result<(), Errno> {
        let connecting = self
            .inner
            .lock()
            .tcb
            .as_ref()
            .is_some_and(|t| matches!(t.state(), State::SynSent | State::SynRcvd));
        if connecting && !nonblock {
            return match self.wait_connected(deadline) {
                Err(Errno::EINPROGRESS) => Err(Errno::EAGAIN),
                connected => connected,
            };
        }
        Ok(())
    }

    /// Reads into `io`. With `peek` the data stays; with `all` the call
    /// waits until `io` is full or the data ends.
    pub fn recv(
        self: &Arc<Self>,
        io: &mut UserIo,
        nonblock: bool,
        peek: bool,
        all: bool,
        deadline: Option<u64>,
    ) -> Result<usize, Errno> {
        let _one = self.receiving.lock();
        let mut got = 0;
        loop {
            let mut taken = Bytes::new();
            {
                let mut inner = self.inner.lock();
                let want = io.remaining().min(COPY_MAX);
                if peek {
                    let n = want.min(inner.rcv.len());
                    inner.rcv.share(0, n, |c| taken.push_shared(c));
                } else {
                    while taken.len() < want {
                        match inner.rcv.pop(want - taken.len()) {
                            Some(chunk) => taken.push_shared(chunk),
                            None => break,
                        }
                    }
                }
                if taken.is_empty() && io.remaining() > 0 {
                    let ended = inner.shut_rd
                        || inner
                            .tcb
                            .as_ref()
                            .is_some_and(|t| t.peer_closed() || t.state() == State::Closed);
                    if got > 0 {
                        return Ok(got);
                    }
                    if let Some(e) = inner.err.take() {
                        return Err(e);
                    }
                    if ended {
                        return Ok(0);
                    }
                    if inner.tcb.is_none() {
                        return Err(Errno::ENOTCONN);
                    }
                }
            }
            if io.remaining() == 0 {
                return Ok(got);
            }
            if taken.is_empty() {
                if nonblock {
                    return Err(Errno::EAGAIN);
                }
                let wake = self.hub.wait(deadline, || {
                    let inner = self.inner.lock();
                    !inner.rcv.is_empty()
                        || inner.shut_rd
                        || inner.err.is_some()
                        || inner
                            .tcb
                            .as_ref()
                            .is_none_or(|t| t.peer_closed() || t.state() == State::Closed)
                });
                wait_result(wake)?;
                continue;
            }
            // Copy with the connection unlocked.
            let mut copied = 0;
            let mut failed = None;
            let mut rest = Bytes::new();
            for chunk in taken.chunks() {
                if failed.is_some() {
                    rest.push_shared(chunk.clone());
                    continue;
                }
                let before = io.done();
                let result = io.put_frame(chunk.page(), chunk.offset(), chunk.len());
                let n = io.done() - before;
                copied += n;
                if let Err(e) = result {
                    failed = Some(e);
                    let mut left = chunk.clone();
                    left.advance(n);
                    rest.push_shared(left);
                }
            }
            got += copied;
            if !peek {
                let after = {
                    let mut inner = self.inner.lock();
                    // What did not reach the application goes back to
                    // the front, as if it had not been read.
                    let mut back: Vec<Chunk> = rest.chunks().cloned().collect();
                    while let Some(chunk) = back.pop() {
                        inner.rcv.push_front(chunk);
                    }
                    if let Some(tcb) = &mut inner.tcb {
                        tcb.consumed(copied);
                    }
                    self.pump(&mut inner)
                };
                self.finish(after);
            }
            if let Some(e) = failed {
                return if got > 0 { Ok(got) } else { Err(e) };
            }
            if peek || !all || io.remaining() == 0 {
                return Ok(got);
            }
        }
    }

    /// Bytes that can be read now.
    pub fn readable(&self) -> usize {
        self.inner.lock().rcv.len()
    }

    /// Bytes written and not yet acknowledged.
    pub fn unsent(&self) -> usize {
        self.inner.lock().snd.len()
    }

    pub fn shutdown(self: &Arc<Self>, read: bool, write: bool) -> Result<(), Errno> {
        let after = {
            let mut inner = self.inner.lock();
            if inner.tcb.as_ref().is_none_or(|t| !t.connected()) && !inner.broken {
                return Err(Errno::ENOTCONN);
            }
            if read {
                inner.shut_rd = true;
                let dropped = inner.rcv.len();
                inner.rcv = Bytes::new();
                if let Some(tcb) = &mut inner.tcb {
                    tcb.consumed(dropped);
                }
            }
            if write && let Some(tcb) = &mut inner.tcb {
                tcb.close();
            }
            let mut after = self.pump(&mut inner);
            after.notify = true;
            after
        };
        self.finish(after);
        Ok(())
    }

    /// The last descriptor is gone.
    pub fn close(self: &Arc<Self>) {
        let (children, after) = {
            let mut inner = self.inner.lock();
            if inner.bound {
                inner.bound = false;
                let mut ports = PORTS.lock();
                if let Some(count) = ports.get_mut(&inner.local.1) {
                    *count -= 1;
                    if *count == 0 {
                        ports.remove(&inner.local.1);
                    }
                }
            }
            let children: Vec<Arc<TcpSock>> = match inner.listen.take() {
                Some(listen) => {
                    let mut listeners = LISTENERS.lock();
                    if listeners
                        .get(&inner.local.1)
                        .is_some_and(|s| Arc::ptr_eq(s, self))
                    {
                        listeners.remove(&inner.local.1);
                    }
                    listen.queue.into_iter().collect()
                }
                None => Vec::new(),
            };
            let unread = !inner.rcv.is_empty();
            let reset = unread || inner.opts.linger == Some(0);
            inner.rcv = Bytes::new();
            inner.shut_rd = true;
            if let Some(tcb) = &mut inner.tcb {
                if reset {
                    // Data nobody will read, or an application that
                    // asked for it: the peer is told at once.
                    tcb.abort();
                } else {
                    tcb.close();
                    tcb.orphan();
                }
            }
            (children, self.pump(&mut inner))
        };
        self.finish(after);
        for child in children {
            child.inner.lock().parent = None;
            child.close();
        }
    }

    pub fn poll(&self) -> Events {
        let inner = self.inner.lock();
        let mut events = 0;
        if let Some(listen) = &inner.listen {
            if !listen.queue.is_empty() {
                events |= POLLIN | POLLRDNORM;
            }
            return events;
        }
        let Some(tcb) = &inner.tcb else {
            // Never connected: as on Linux, writable and hung up.
            return POLLOUT | POLLWRNORM | POLLHUP;
        };
        let state = tcb.state();
        let peer_closed = tcb.peer_closed();
        if !inner.rcv.is_empty() || peer_closed || inner.shut_rd || state == State::Closed {
            events |= POLLIN | POLLRDNORM;
        }
        if peer_closed || inner.shut_rd {
            events |= POLLRDHUP;
        }
        if inner.err.is_some() {
            events |= POLLERR;
        }
        if state == State::Closed || (peer_closed && !tcb.can_send()) {
            events |= POLLHUP;
        }
        // A broken or closed socket is writable: the write says why it fails.
        if inner.broken
            || state == State::Closed
            || (tcb.can_send() && has_room(inner.opts.snd_buf, inner.snd.len()))
        {
            events |= POLLOUT | POLLWRNORM;
        }
        events
    }
}

fn config(route: &Route, opts: &Options) -> Config {
    let mss = (route.mtu - 40).min(0xffff) as u16;
    let mss = opts.mss.map_or(mss, |most| most.min(mss));
    Config {
        mss,
        gso: match route.via {
            // Nothing cuts what this machine sends itself: a segment is
            // as large as a packet can be.
            Via::Loop => usize::from(mss),
            Via::Iface(_) if route.segments => GSO_MAX,
            Via::Iface(_) => usize::from(mss),
        },
        rcv_buf: opts.rcv_buf,
    }
}

/// A port nobody uses, by `free`'s account.
fn free_port(free: impl Fn(u16) -> bool) -> Option<u16> {
    const FIRST: u32 = 32768;
    const COUNT: u32 = 28232;
    let start = random_u32() % COUNT;
    (0..COUNT)
        .map(|i| (FIRST + (start + i) % COUNT) as u16)
        .find(|p| free(*p))
}

/// A segment arrived.
pub fn input(src: Ip4, dst: Ip4, h: &Tcp, data: Bytes) {
    let key = ((dst, h.dst), (src, h.src));
    let existing = CONNS.lock().get(&key).cloned();
    let now = now_ns();
    if let Some(sock) = existing {
        let mut data = Some(data);
        let (after, recycled) = {
            let mut inner = sock.inner.lock();
            let recycle = h.flags & 0x3f == SYN
                && inner
                    .tcb
                    .as_ref()
                    .is_some_and(|t| t.state() == State::TimeWait);
            if recycle {
                // A new connection on the addresses of one that is over
                // and only waits out late segments.
                if let Some(tcb) = &mut inner.tcb {
                    tcb.abort();
                }
                (sock.pump(&mut inner), true)
            } else {
                let (established, room) = {
                    let Inner {
                        tcb: Some(tcb),
                        rcv,
                        snd,
                        shut_rd,
                        opts,
                        ..
                    } = &mut *inner
                    else {
                        return;
                    };
                    let was = tcb.state();
                    let had_room = has_room(opts.snd_buf, snd.len());
                    let mut dropped = 0;
                    let payload = data.take().unwrap_or_default();
                    let acked = tcb.input(h, payload, now, &mut |d: Bytes| {
                        if *shut_rd {
                            dropped += d.len();
                        } else {
                            rcv.append(d);
                        }
                    });
                    snd.advance(acked.min(snd.len()));
                    if dropped > 0 {
                        tcb.consumed(dropped);
                    }
                    // A writer is told of room once there is enough of
                    // it, not at every acknowledgement: woken for each, it
                    // would run once per segment to add one segment.
                    let room = acked > 0
                        && (snd.is_empty() || (!had_room && has_room(opts.snd_buf, snd.len())));
                    (
                        was == State::SynRcvd && tcb.state() == State::Established,
                        room,
                    )
                };
                let mut after = sock.pump(&mut inner);
                after.notify |= room;
                after.established = established && inner.parent.is_some();
                (after, false)
            }
        };
        sock.finish(after);
        // The old connection is gone: the SYN is looked at afresh.
        if let (true, Some(data)) = (recycled, data) {
            input_new(src, dst, h, data, now);
        }
        return;
    }
    input_new(src, dst, h, data, now);
}

/// A segment for which there is no connection.
fn input_new(src: Ip4, dst: Ip4, h: &Tcp, data: Bytes, now: u64) {
    let key = ((dst, h.dst), (src, h.src));
    let listener = if h.flags & 0x3f == SYN {
        LISTENERS.lock().get(&h.dst).cloned()
    } else {
        None
    };
    let accepted = listener.as_ref().and_then(|listener| {
        let mut inner = listener.inner.lock();
        if inner.local.0 != ANY && inner.local.0 != dst {
            return None;
        }
        let opts = inner.opts;
        let listen = inner.listen.as_mut()?;
        if listen.pending >= listen.backlog {
            // Full: the peer's SYN is dropped and it tries again.
            return Some(None);
        }
        listen.pending += 1;
        Some(Some(opts))
    });
    match accepted {
        Some(None) => {}
        Some(Some(opts)) => {
            let listener = listener.expect("an accepted SYN has a listener");
            let made = super::route(src, dst).ok().and_then(|route| {
                let child = TcpSock::with(opts);
                let mut conns = CONNS.lock();
                if conns.contains_key(&key) {
                    return None;
                }
                conns.insert(key, child.clone());
                Some((child, route))
            });
            let Some((child, mut route)) = made else {
                if let Some(listen) = &mut listener.inner.lock().listen {
                    listen.pending -= 1;
                }
                return;
            };
            let after = {
                let mut inner = child.inner.lock();
                inner.local = key.0;
                inner.remote = key.1;
                inner.in_table = true;
                inner.parent = Some(Arc::downgrade(&listener));
                let mut tcb = Tcb::accept(config(&route, &opts), random_u32(), h, now);
                opts.apply(&mut tcb, &mut route);
                inner.route = Some(route);
                inner.tcb = Some(tcb);
                child.pump(&mut inner)
            };
            child.finish(after);
        }
        None => {
            // Nobody there: say so.
            let Some(reply) = reset_for(h, data.len()) else {
                return;
            };
            let Ok(route) = super::route(src, dst) else {
                return;
            };
            let mut head = vec![0u8; L4 + TCP_LEN];
            reply.write(&mut head[L4..]);
            let pseudo = Sum::new().pseudo(dst, src, PROTO_TCP, TCP_LEN).fold();
            head[L4 + 16..L4 + 18].copy_from_slice(&pseudo.to_be_bytes());
            let p = Packet {
                head,
                body: Bytes::new(),
                gso: 0,
                csum: Some((L4 as u16, 16)),
            };
            super::send_ip(&route, src, PROTO_TCP, p);
        }
    }
}

/// When the earliest timer of a connection is due.
pub fn next_timer() -> u64 {
    NEXT_TIMER.load(Ordering::Acquire)
}

/// Runs the timers that are due.
pub fn timers(now: u64) {
    if now < next_timer() {
        return;
    }
    loop {
        let due = {
            let mut timers = TIMERS.lock();
            match timers.first_key_value() {
                Some((&key, _)) if key.0 <= now => timers.remove(&key).map(|sock| (key, sock)),
                _ => {
                    let next = timers.keys().next().map_or(u64::MAX, |k| k.0);
                    NEXT_TIMER.store(next, Ordering::Release);
                    return;
                }
            }
        };
        let Some((key, sock)) = due else { continue };
        let Some(sock) = sock.upgrade() else { continue };
        let after = {
            let mut inner = sock.inner.lock();
            if inner.timer == Some(key) {
                inner.timer = None;
            }
            if let Some(tcb) = &mut inner.tcb {
                tcb.on_timers(now);
            }
            sock.pump(&mut inner)
        };
        sock.finish(after);
    }
}

/// Whether a send buffer of `size` bytes that holds `held` has room worth
/// waking a writer for: a third of it free.
fn has_room(size: usize, held: usize) -> bool {
    let space = size.saturating_sub(held);
    space > 0 && space >= size / 3
}

/// The card has room again: the connections that waited for it go on.
pub fn resume() {
    let waiting = core::mem::take(&mut *BLOCKED.lock());
    for sock in waiting.iter().filter_map(Weak::upgrade) {
        let after = {
            let mut inner = sock.inner.lock();
            inner.blocked = false;
            sock.pump(&mut inner)
        };
        sock.finish(after);
    }
}
