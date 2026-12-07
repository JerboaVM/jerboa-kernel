//! Route netlink sockets: a program asks what interfaces, addresses and
//! routes the machine has, and reads the answer. The answers are made by
//! `jk_core::netlink` when the question is sent, so a socket holds only
//! what it has not read yet.

use alloc::collections::{BTreeSet, VecDeque};
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::{S_IFSOCK, Stat};
use jk_core::netlink;
use jk_hal::sync::SpinLock;

use super::socket::MSG_PEEK;
use crate::fs::{Events, File, POLLIN, POLLOUT, POLLRDNORM, POLLWRNORM, PollHub, wait_result};
use crate::uaccess::UserIo;

/// The most a program may leave unread; a question past it is
/// `ENOBUFS`, as when Linux's socket buffer is full.
const QUEUED_MAX: usize = 256 * 1024;
/// The most one batch of questions may be.
const SENT_MAX: usize = 64 * 1024;

/// Port numbers in use. A socket bound without one gets its process's
/// number if free and one counted down from the top otherwise, as Linux
/// gives negative numbers.
static PORTS: SpinLock<BTreeSet<u32>> = SpinLock::new(BTreeSet::new());
static NEXT: AtomicU32 = AtomicU32::new(u32::MAX - 4095);

struct Inner {
    /// 0 until bound.
    port: u32,
    queue: VecDeque<Vec<u8>>,
    queued: usize,
    shut_rd: bool,
}

pub struct NetlinkSock {
    inner: SpinLock<Inner>,
    pub hub: PollHub,
}

/// What `recv` moved.
pub struct Read {
    pub copied: usize,
    pub len: usize,
}

impl Default for NetlinkSock {
    fn default() -> Self {
        Self::new()
    }
}

impl NetlinkSock {
    pub fn new() -> NetlinkSock {
        NetlinkSock {
            inner: SpinLock::new(Inner {
                port: 0,
                queue: VecDeque::new(),
                queued: 0,
                shut_rd: false,
            }),
            hub: PollHub::new(),
        }
    }

    /// The socket's port, which binds it if it had none.
    pub fn port(&self, pid: u32) -> u32 {
        let mut inner = self.inner.lock();
        if inner.port == 0 {
            let mut ports = PORTS.lock();
            let mut port = pid;
            while port == 0 || ports.contains(&port) {
                port = NEXT.fetch_sub(1, Ordering::Relaxed);
            }
            ports.insert(port);
            inner.port = port;
        }
        inner.port
    }

    /// `bind`: to `want`, or to a port of the kernel's choosing for 0.
    pub fn bind(&self, want: u32, pid: u32) -> Result<(), Errno> {
        if want == 0 {
            self.port(pid);
            return Ok(());
        }
        let mut inner = self.inner.lock();
        if inner.port == want {
            return Ok(());
        }
        if inner.port != 0 {
            return Err(Errno::EINVAL);
        }
        if !PORTS.lock().insert(want) {
            return Err(Errno::EADDRINUSE);
        }
        inner.port = want;
        Ok(())
    }

    /// Takes a batch of questions and queues their answers.
    pub fn send(&self, io: &mut UserIo, pid: u32) -> Result<usize, Errno> {
        let len = io.remaining();
        if len > SENT_MAX {
            return Err(Errno::EMSGSIZE);
        }
        let mut sent = vec![0u8; len];
        io.take(&mut sent)?;
        let port = self.port(pid);
        let answers = netlink::answer(&sent, &super::links(), port);
        {
            let mut inner = self.inner.lock();
            let more: usize = answers.iter().map(Vec::len).sum();
            if inner.queued + more > QUEUED_MAX {
                return Err(Errno::ENOBUFS);
            }
            inner.queued += more;
            inner.queue.extend(answers);
        }
        self.hub.notify();
        Ok(len)
    }

    /// Reads one answer: what of it fits `io`.
    pub fn recv(&self, io: &mut UserIo, flags: u32, nonblock: bool) -> Result<Read, Errno> {
        loop {
            let taken = {
                let mut inner = self.inner.lock();
                if flags & MSG_PEEK != 0 {
                    inner.queue.front().cloned()
                } else {
                    let taken = inner.queue.pop_front();
                    if let Some(m) = &taken {
                        inner.queued -= m.len();
                    }
                    taken
                }
            };
            if let Some(m) = taken {
                let n = m.len().min(io.remaining());
                io.put(&m[..n])?;
                return Ok(Read {
                    copied: n,
                    len: m.len(),
                });
            }
            if self.inner.lock().shut_rd {
                return Ok(Read { copied: 0, len: 0 });
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            wait_result(self.hub.wait(None, || {
                let inner = self.inner.lock();
                !inner.queue.is_empty() || inner.shut_rd
            }))?;
        }
    }

    pub fn shutdown(&self, read: bool) {
        if read {
            self.inner.lock().shut_rd = true;
            self.hub.notify();
        }
    }
}

impl File for NetlinkSock {
    fn read(&self, io: &mut UserIo, nonblock: bool) -> Result<usize, Errno> {
        self.recv(io, 0, nonblock).map(|r| r.copied)
    }

    fn write(&self, io: &mut UserIo, _nonblock: bool) -> Result<usize, Errno> {
        let pid = crate::sched::current()
            .process
            .as_ref()
            .map_or(0, |p| p.pid);
        self.send(io, pid)
    }

    fn poll(&self) -> Events {
        let inner = self.inner.lock();
        let mut events = POLLOUT | POLLWRNORM;
        if !inner.queue.is_empty() || inner.shut_rd {
            events |= POLLIN | POLLRDNORM;
        }
        events
    }

    fn hub(&self) -> Option<&PollHub> {
        Some(&self.hub)
    }

    fn ioctl(&self, cmd: usize, arg: usize) -> Result<usize, Errno> {
        const FIONREAD: usize = 0x541b;
        if cmd != FIONREAD {
            return Err(Errno::ENOTTY);
        }
        let next = self.inner.lock().queue.front().map_or(0, Vec::len);
        crate::uaccess::write_u32(arg, next as u32)?;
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

impl Drop for NetlinkSock {
    fn drop(&mut self) {
        let port = self.inner.lock().port;
        if port != 0 {
            PORTS.lock().remove(&port);
        }
    }
}
