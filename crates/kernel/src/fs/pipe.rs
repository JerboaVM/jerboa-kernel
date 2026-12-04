//! Pipes.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec;
use core::any::Any;

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::{S_IFIFO, Stat};
use jk_hal::sync::SpinLock;

use super::{Events, File, POLLERR, POLLHUP, POLLIN, POLLOUT, PollHub, wait_result};
use crate::signal::{self, SIGPIPE, SigInfo};
use crate::uaccess::UserIo;

/// Bytes a pipe holds before writers wait.
pub const CAPACITY: usize = 65536;
/// A write of at most this many bytes is never interleaved with another.
pub const PIPE_BUF: usize = 4096;

struct State {
    data: VecDeque<u8>,
    readers: usize,
    writers: usize,
}

struct Pipe {
    state: SpinLock<State>,
    hub: PollHub,
}

/// The end of a pipe that reads.
pub struct Reader(Arc<Pipe>);
/// The end of a pipe that writes.
pub struct Writer(Arc<Pipe>);

/// A new pipe: its reading and its writing end.
pub fn new() -> (Arc<Reader>, Arc<Writer>) {
    let pipe = Arc::new(Pipe {
        state: SpinLock::new(State {
            data: VecDeque::new(),
            readers: 1,
            writers: 1,
        }),
        hub: PollHub::new(),
    });
    (Arc::new(Reader(pipe.clone())), Arc::new(Writer(pipe)))
}

fn fifo_stat() -> Stat {
    Stat {
        mode: S_IFIFO | 0o600,
        nlink: 1,
        blksize: 4096,
        ..Stat::default()
    }
}

impl File for Reader {
    fn read(&self, io: &mut UserIo, nonblock: bool) -> Result<usize, Errno> {
        if io.remaining() == 0 {
            return Ok(0);
        }
        let pipe = &self.0;
        loop {
            // Take the bytes out under the lock and copy them to the
            // application after releasing it: the copy may fault.
            let taken: alloc::vec::Vec<u8> = {
                let mut state = pipe.state.lock();
                let n = state.data.len().min(io.remaining());
                if n == 0 && state.writers == 0 {
                    return Ok(0);
                }
                // Whole slices at a time: a pipe moves kilobytes per call.
                let mut taken = alloc::vec::Vec::with_capacity(n);
                let (front, back) = state.data.as_slices();
                let first = front.len().min(n);
                taken.extend_from_slice(&front[..first]);
                taken.extend_from_slice(&back[..n - first]);
                state.data.drain(..n);
                taken
            };
            if !taken.is_empty() {
                let before = io.done();
                let result = io.put(&taken);
                let copied = io.done() - before;
                if copied < taken.len() {
                    // The application's buffer was not all there: what did
                    // not reach it goes back to the front of the pipe, as
                    // if it had never been read.
                    let mut state = pipe.state.lock();
                    for &byte in taken[copied..].iter().rev() {
                        state.data.push_front(byte);
                    }
                }
                pipe.hub.notify();
                return if copied > 0 { Ok(copied) } else { result };
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            wait_result(pipe.hub.wait(None, || {
                let state = pipe.state.lock();
                !state.data.is_empty() || state.writers == 0
            }))?;
        }
    }

    fn poll(&self) -> Events {
        let state = self.0.state.lock();
        let mut events = 0;
        if !state.data.is_empty() {
            events |= POLLIN;
        }
        if state.writers == 0 {
            events |= POLLHUP;
        }
        events
    }

    fn hub(&self) -> Option<&PollHub> {
        Some(&self.0.hub)
    }

    fn stat(&self) -> Stat {
        fifo_stat()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.state.lock().readers -= 1;
        self.0.hub.notify();
    }
}

impl File for Writer {
    fn write(&self, io: &mut UserIo, nonblock: bool) -> Result<usize, Errno> {
        let pipe = &self.0;
        let total = io.remaining();
        if total == 0 {
            return Ok(0);
        }
        // Copy from the application first: the copy may fault, and must not
        // happen under the pipe's lock.
        let mut bytes = vec![0u8; total.min(CAPACITY)];
        let mut written = 0;
        while io.remaining() > 0 {
            let n = match io.take(&mut bytes) {
                Ok(n) => n,
                Err(_) if written > 0 => return Ok(written),
                Err(e) => return Err(e),
            };
            let mut sent = 0;
            while sent < n {
                // A small write goes in whole or not at all.
                let atomic = total <= PIPE_BUF;
                let pushed = {
                    let mut state = pipe.state.lock();
                    if state.readers == 0 {
                        drop(state);
                        signal::send_thread(&crate::sched::current(), SigInfo::kernel(SIGPIPE));
                        return if written > 0 {
                            Ok(written)
                        } else {
                            Err(Errno::EPIPE)
                        };
                    }
                    let room = CAPACITY - state.data.len();
                    let want = n - sent;
                    let take = if atomic && room < want {
                        0
                    } else {
                        room.min(want)
                    };
                    state.data.extend(bytes[sent..sent + take].iter());
                    take
                };
                if pushed > 0 {
                    sent += pushed;
                    written += pushed;
                    pipe.hub.notify();
                    continue;
                }
                if nonblock {
                    return if written > 0 {
                        Ok(written)
                    } else {
                        Err(Errno::EAGAIN)
                    };
                }
                let need = if atomic { n - sent } else { 1 };
                let wake = pipe.hub.wait(None, || {
                    let state = pipe.state.lock();
                    state.readers == 0 || CAPACITY - state.data.len() >= need
                });
                if let Err(e) = wait_result(wake) {
                    // Part of the data is already in the pipe: the call
                    // cannot run again, it reports what it wrote.
                    return if written > 0 { Ok(written) } else { Err(e) };
                }
            }
        }
        Ok(written)
    }

    fn poll(&self) -> Events {
        let state = self.0.state.lock();
        let mut events = 0;
        if state.readers == 0 {
            events |= POLLERR;
        } else if CAPACITY - state.data.len() >= PIPE_BUF {
            events |= POLLOUT;
        }
        events
    }

    fn hub(&self) -> Option<&PollHub> {
        Some(&self.0.hub)
    }

    fn stat(&self) -> Stat {
        fifo_stat()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.0.state.lock().writers -= 1;
        self.0.hub.notify();
    }
}
