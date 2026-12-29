//! Open files and the descriptor table.
//!
//! A descriptor refers to an *open file description* ([`OpenFile`]): the
//! file, its status flags and its position, shared by every descriptor
//! duplicated from it. The file itself is anything that implements
//! [`File`]: the console, a pipe end, an event counter, an epoll instance.
//! Files on disk and sockets join them in later phases.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::Stat;
use jk_hal::sync::SpinLock;

use crate::sched::wait::{WaitQueue, Wake};
use crate::sync::Mutex;
use crate::uaccess::UserIo;

pub mod cache;
pub mod devices;
pub mod disk;
pub mod epoll;
pub mod eventfd;
pub mod inotify;
pub mod lock;
pub mod mount;
pub mod pidfd;
pub mod pipe;
pub mod share;
pub mod signalfd;
pub mod timerfd;

/// Readiness, with the bit values `poll` and `epoll` share.
pub type Events = u32;
pub const POLLIN: Events = 0x001;
pub const POLLPRI: Events = 0x002;
pub const POLLOUT: Events = 0x004;
pub const POLLERR: Events = 0x008;
pub const POLLHUP: Events = 0x010;
pub const POLLNVAL: Events = 0x020;
pub const POLLRDNORM: Events = 0x040;
pub const POLLWRNORM: Events = 0x100;
pub const POLLRDHUP: Events = 0x2000;

pub const O_ACCMODE: u32 = 0o3;
pub const O_WRONLY: u32 = 0o1;
pub const O_RDWR: u32 = 0o2;
pub const O_CREAT: u32 = 0o100;
pub const O_EXCL: u32 = 0o200;
pub const O_TRUNC: u32 = 0o1000;
pub const O_APPEND: u32 = 0o2000;
pub const O_NONBLOCK: u32 = 0o4000;
pub const O_CLOEXEC: u32 = 0o2000000;
#[cfg(target_arch = "x86_64")]
pub const O_DIRECTORY: u32 = 0o200000;
#[cfg(any(target_arch = "aarch64", target_family = "wasm"))]
pub const O_DIRECTORY: u32 = 0o40000;
#[cfg(target_arch = "x86_64")]
pub const O_DIRECT: u32 = 0o40000;
#[cfg(any(target_arch = "aarch64", target_family = "wasm"))]
pub const O_DIRECT: u32 = 0o200000;
pub const O_DSYNC: u32 = 0o10000;
/// `O_DSYNC` is one of its two bits.
pub const O_SYNC: u32 = 0o4010000;
/// The descriptor names the file and does not read or write it.
pub const O_PATH: u32 = 0o10000000;
/// What an open file remembers of the flags it was opened with.
pub const O_STATUS: u32 = O_ACCMODE | O_APPEND | O_NONBLOCK | O_DIRECT | O_SYNC | O_PATH;

/// Something a descriptor can refer to. The defaults describe a file that
/// supports nothing, so each kind only writes what it has.
pub trait File: Send + Sync {
    /// Reads into `io`. `nonblock` asks for `EAGAIN` instead of a wait.
    fn read(&self, _io: &mut UserIo, _nonblock: bool) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    /// Writes from `io`.
    fn write(&self, _io: &mut UserIo, _nonblock: bool) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    /// Whether the file has positions: `lseek`, `pread` and `pwrite` work
    /// and reads and writes advance the descriptor's offset.
    fn seekable(&self) -> bool {
        false
    }

    /// Reads at `offset`.
    fn read_at(&self, _io: &mut UserIo, _offset: u64) -> Result<usize, Errno> {
        Err(Errno::ESPIPE)
    }

    /// Writes at `offset`, or at the end of the file for `None`. Returns
    /// the bytes written and where the write ended.
    fn write_at(&self, _io: &mut UserIo, _offset: Option<u64>) -> Result<(usize, u64), Errno> {
        Err(Errno::ESPIPE)
    }

    /// The size, for a file with positions.
    fn size(&self) -> Result<u64, Errno> {
        Err(Errno::ESPIPE)
    }

    /// Sets the size, for a file that is not on a disk.
    fn truncate(&self, _size: u64) -> Result<(), Errno> {
        Err(Errno::EINVAL)
    }

    /// Makes what was written durable. With `data_only`, what reading the
    /// data back needs and no more: `fdatasync`.
    fn sync(&self, _data_only: bool) -> Result<(), Errno> {
        Err(Errno::EINVAL)
    }

    /// The file on disk behind the descriptor, if it is one.
    fn node(&self) -> Option<&Arc<disk::Node>> {
        None
    }

    /// What can be done now without waiting.
    fn poll(&self) -> Events {
        POLLIN | POLLOUT
    }

    /// Where changes of readiness are announced. A file without one is
    /// always ready and cannot be added to an epoll instance.
    fn hub(&self) -> Option<&PollHub> {
        None
    }

    fn ioctl(&self, _cmd: usize, _arg: usize) -> Result<usize, Errno> {
        Err(Errno::ENOTTY)
    }

    fn stat(&self) -> Stat;

    /// For the code that needs the concrete kind (`epoll_ctl` on an epoll
    /// instance, `timerfd_settime` on a timer).
    fn as_any(&self) -> &dyn Any;
}

/// Told when a file's readiness changes.
pub trait Observer: Send + Sync {
    fn notify(&self);
}

/// The observers of one file and the threads blocked on it.
pub struct PollHub {
    observers: SpinLock<Vec<Weak<dyn Observer>>>,
    waiters: WaitQueue,
}

impl PollHub {
    pub const fn new() -> Self {
        Self {
            observers: SpinLock::new(Vec::new()),
            waiters: WaitQueue::new(),
        }
    }

    pub fn add(&self, observer: Weak<dyn Observer>) {
        self.observers.lock().push(observer);
    }

    /// Removes `observer`, and every observer that no longer exists.
    pub fn remove(&self, observer: &Arc<dyn Observer>) {
        let target = Arc::as_ptr(observer).cast::<()>();
        self.observers
            .lock()
            .retain(|o| o.strong_count() > 0 && o.as_ptr().cast::<()>() != target);
    }

    /// Announces that readiness changed: wakes the threads blocked on the
    /// file and tells the observers. Call it after releasing the file's
    /// own lock.
    pub fn notify(&self) {
        self.waiters.wake_all();
        let observers: Vec<Arc<dyn Observer>> = {
            let mut list = self.observers.lock();
            if list.is_empty() {
                return;
            }
            list.retain(|o| o.strong_count() > 0);
            list.iter().filter_map(Weak::upgrade).collect()
        };
        for observer in observers {
            observer.notify();
        }
    }

    /// Blocks until `ready` holds, a signal arrives or `deadline` passes.
    /// `ready` is evaluated under the hub's lock: a `notify` after the
    /// condition changed is never missed.
    pub fn wait(&self, deadline: Option<u64>, ready: impl FnMut() -> bool) -> Wake {
        self.waiters.wait(deadline, true, ready)
    }
}

impl Default for PollHub {
    fn default() -> Self {
        Self::new()
    }
}

/// Turns the outcome of an interruptible wait without a deadline into the
/// error a blocking read or write returns.
pub fn wait_result(wake: Wake) -> Result<(), Errno> {
    match wake {
        Wake::Ready => Ok(()),
        // The call made no progress yet, so it can simply run again.
        Wake::Interrupted => Err(Errno::ERESTARTSYS),
        Wake::TimedOut => Err(Errno::EAGAIN),
    }
}

/// An open file description.
pub struct OpenFile {
    pub file: Arc<dyn File>,
    /// Access mode and status flags (`O_NONBLOCK`, `O_APPEND`).
    flags: AtomicU32,
    /// The offset of the next read or write, for a file with positions.
    /// Held while the transfer runs: two reads through one description
    /// never get the same bytes.
    pub pos: Mutex<u64>,
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        // The locks it held are for nobody now.
        lock::closed(self);
        if inotify::active()
            && let Some(node) = self.file.node()
        {
            let how = if self.flags() & O_ACCMODE != 0 {
                inotify::IN_CLOSE_WRITE
            } else {
                inotify::IN_CLOSE_NOWRITE
            };
            node.tell(how);
        }
    }
}

impl OpenFile {
    pub fn new(file: Arc<dyn File>, flags: u32) -> Arc<Self> {
        Arc::new(Self {
            file,
            flags: AtomicU32::new(flags & !O_CLOEXEC),
            pos: Mutex::new(0),
        })
    }

    pub fn flags(&self) -> u32 {
        self.flags.load(Ordering::Relaxed)
    }

    /// `fcntl(F_SETFL)`: only the status flags change, and not `O_SYNC`
    /// nor `O_DSYNC`, which Linux leaves as they are too.
    pub fn set_status_flags(&self, flags: u32) {
        const SETTABLE: u32 = O_APPEND | O_NONBLOCK | O_DIRECT;
        let keep = self.flags() & !SETTABLE;
        self.flags
            .store(keep | (flags & SETTABLE), Ordering::Relaxed);
    }

    pub fn nonblocking(&self) -> bool {
        self.flags() & O_NONBLOCK != 0
    }

    pub fn readable(&self) -> bool {
        self.flags() & O_ACCMODE != O_WRONLY && self.flags() & O_PATH == 0
    }

    pub fn writable(&self) -> bool {
        self.flags() & O_ACCMODE != 0 && self.flags() & O_PATH == 0
    }

    pub fn read(&self, io: &mut UserIo) -> Result<usize, Errno> {
        if !self.readable() {
            return Err(Errno::EBADF);
        }
        if self.file.seekable() {
            let mut pos = self.pos.lock();
            let n = self.file.read_at(io, *pos)?;
            *pos += n as u64;
            return Ok(n);
        }
        self.file.read(io, self.nonblocking())
    }

    pub fn write(&self, io: &mut UserIo) -> Result<usize, Errno> {
        if !self.writable() {
            return Err(Errno::EBADF);
        }
        if self.file.seekable() {
            let n = {
                let mut pos = self.pos.lock();
                let at = (self.flags() & O_APPEND == 0).then_some(*pos);
                let (n, end) = self.file.write_at(io, at)?;
                *pos = end;
                n
            };
            return self.settled(n);
        }
        self.file.write(io, self.nonblocking())
    }

    /// Writes at `offset`. With `O_APPEND`, at the end all the same:
    /// POSIX has it otherwise, and Linux does this and says so.
    pub fn write_at(&self, io: &mut UserIo, offset: u64) -> Result<usize, Errno> {
        if !self.writable() {
            return Err(Errno::EBADF);
        }
        let at = (self.flags() & O_APPEND == 0).then_some(offset);
        let (n, _) = self.file.write_at(io, at)?;
        self.settled(n)
    }

    /// What a write of `n` bytes answers: with `O_SYNC` or `O_DSYNC`, not
    /// before they are durable. With `O_DIRECT` neither. Linux promises
    /// less there, that they do not stay in its memory, but a program
    /// that asks for it may order its writes by it and never sync:
    /// InnoDB does with the copy that repairs a page half written.
    fn settled(&self, n: usize) -> Result<usize, Errno> {
        let flags = self.flags();
        if n > 0 && flags & (O_DIRECT | O_SYNC) != 0 {
            self.file.sync(flags & O_SYNC != O_SYNC)?;
        }
        Ok(n)
    }
}

#[derive(Clone)]
struct Slot {
    file: Arc<OpenFile>,
    cloexec: bool,
}

/// Most descriptors a process may have open, whatever it asks for: where
/// `RLIMIT_NOFILE` starts and what it does not pass.
pub const MAX_FDS: usize = 1 << 20;

/// The descriptors of a process.
pub struct FdTable {
    slots: SpinLock<Vec<Option<Slot>>>,
    /// The soft `RLIMIT_NOFILE`: no descriptor is given from here on.
    limit: AtomicUsize,
}

impl FdTable {
    /// A table with the console on descriptors 0, 1 and 2.
    pub fn with_console() -> Self {
        let console: Arc<dyn File> = Arc::new(devices::Console);
        let slots = [0, O_WRONLY, O_WRONLY]
            .into_iter()
            .map(|flags| {
                Some(Slot {
                    file: OpenFile::new(console.clone(), flags),
                    cloexec: false,
                })
            })
            .collect();
        Self {
            slots: SpinLock::new(slots),
            limit: AtomicUsize::new(MAX_FDS),
        }
    }

    /// The table of a new process: the same descriptors for the same
    /// open files, positions and flags included (`fork`).
    pub fn fork(&self) -> Self {
        Self {
            slots: SpinLock::new(self.slots.lock().clone()),
            limit: AtomicUsize::new(self.limit()),
        }
    }

    /// The first number no new descriptor gets. The ones open already
    /// past it stay.
    pub fn limit(&self) -> usize {
        self.limit.load(Ordering::Relaxed)
    }

    pub fn set_limit(&self, limit: usize) {
        self.limit.store(limit.min(MAX_FDS), Ordering::Relaxed);
    }

    pub fn get(&self, fd: usize) -> Result<Arc<OpenFile>, Errno> {
        // An `int`, as Linux reads it: the high bits of the register are
        // whatever the caller left there.
        self.slots
            .lock()
            .get(fd as u32 as usize)
            .and_then(|s| s.as_ref())
            .map(|s| s.file.clone())
            .ok_or(Errno::EBADF)
    }

    /// Installs `file` at the lowest free descriptor not below `min`.
    pub fn install(&self, file: Arc<OpenFile>, cloexec: bool, min: usize) -> Result<usize, Errno> {
        let limit = self.limit();
        if min > 0 && min >= limit {
            return Err(Errno::EINVAL);
        }
        let mut slots = self.slots.lock();
        let fd = (min..slots.len())
            .find(|&i| slots[i].is_none())
            .unwrap_or(slots.len().max(min));
        if fd >= limit {
            return Err(Errno::EMFILE);
        }
        if fd >= slots.len() {
            slots.resize(fd + 1, None);
        }
        slots[fd] = Some(Slot { file, cloexec });
        Ok(fd)
    }

    /// `dup2`/`dup3`: makes `new` refer to what `old` refers to, closing
    /// what `new` referred to.
    pub fn replace(&self, old: usize, new: usize, cloexec: bool) -> Result<usize, Errno> {
        if new >= self.limit() {
            return Err(Errno::EBADF);
        }
        let closed = {
            let mut slots = self.slots.lock();
            let file = slots
                .get(old)
                .and_then(|s| s.as_ref())
                .map(|s| s.file.clone())
                .ok_or(Errno::EBADF)?;
            if new >= slots.len() {
                slots.resize(new + 1, None);
            }
            slots[new].replace(Slot { file, cloexec })
        };
        // The old file is released outside the table's lock: its end may
        // wake threads.
        drop(closed);
        Ok(new)
    }

    pub fn close(&self, fd: usize) -> Result<(), Errno> {
        let closed = self
            .slots
            .lock()
            .get_mut(fd)
            .and_then(Option::take)
            .ok_or(Errno::EBADF)?;
        drop(closed);
        Ok(())
    }

    pub fn cloexec(&self, fd: usize) -> Result<bool, Errno> {
        self.slots
            .lock()
            .get(fd)
            .and_then(|s| s.as_ref())
            .map(|s| s.cloexec)
            .ok_or(Errno::EBADF)
    }

    pub fn set_cloexec(&self, fd: usize, on: bool) -> Result<(), Errno> {
        let mut slots = self.slots.lock();
        let slot = slots
            .get_mut(fd)
            .and_then(|s| s.as_mut())
            .ok_or(Errno::EBADF)?;
        slot.cloexec = on;
        Ok(())
    }

    /// Closes every descriptor: the end of the process.
    pub fn close_all(&self) {
        let closed = core::mem::take(&mut *self.slots.lock());
        drop(closed);
    }

    /// One past the highest descriptor that may be open.
    pub fn capacity(&self) -> usize {
        self.slots.lock().len()
    }

    /// Number of open descriptors.
    pub fn count(&self) -> usize {
        self.slots.lock().iter().filter(|s| s.is_some()).count()
    }
}
