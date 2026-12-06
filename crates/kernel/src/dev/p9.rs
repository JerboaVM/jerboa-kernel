//! The 9p transport: virtio-9p (VIRTIO 1.2, section 5.x "9P Transport").
//!
//! One queue. A request is a chain of two buffers, one the device reads
//! and one it writes the answer in; this driver has one of each and so
//! one request at a time, which is also how the server answers them. What
//! the messages say is `jk_core::p9`'s and `fs::share`'s business: here
//! they are bytes out and bytes in.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use jk_core::virtq::Seg;
use jk_hal::addr::PAGE_SIZE;
use jk_hal::dma::Dma;
use jk_hal::sync::SpinLock;

use super::pci::{Bus, Function};
use super::virtio::{Device, Error, Notifier, Vq};
use crate::sched::wait::WaitQueue;
use crate::sync::Mutex;

/// The device has a mount tag.
const F_MOUNT_TAG: u64 = 1;
/// Each buffer: 2^5 pages.
const ORDER: usize = 5;
/// The largest message in either direction.
pub const MSIZE: usize = PAGE_SIZE << ORDER;
/// The longest tag the contract allows.
const TAG_MAX: usize = 64;

/// The device broke the queue's rules and is no longer used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Broken;

struct Queue {
    vq: Vq,
    broken: bool,
}

pub struct Channel {
    tag: String,
    slot: u8,
    /// One request at a time: both buffers are its until it is answered.
    turn: Mutex<()>,
    queue: SpinLock<Queue>,
    notifier: Notifier,
    request: Dma,
    answer: Dma,
    answered: WaitQueue,
}

impl Channel {
    /// Starts the driver of the 9p device `function`.
    pub fn start(bus: &'static Bus, function: Function) -> Result<Arc<Channel>, Error> {
        let mut dev = Device::open(bus, &function)?;
        // No event index: one request is out at a time, and its answer is
        // always waited for.
        dev.negotiate(F_MOUNT_TAG, F_MOUNT_TAG)?;
        let len = usize::from(dev.config16(0).ok_or(Error::Config)?);
        if len == 0 || len > TAG_MAX {
            dev.fail();
            return Err(Error::Config);
        }
        let mut tag = vec![0u8; len];
        for (i, byte) in tag.iter_mut().enumerate() {
            *byte = dev.config8(2 + i).ok_or(Error::Config)?;
        }
        let Ok(tag) = String::from_utf8(tag) else {
            dev.fail();
            return Err(Error::Config);
        };
        let (vq, irq) = dev.queue(0, 8)?;
        let channel = Arc::new(Channel {
            tag,
            slot: dev.slot(),
            turn: Mutex::new(()),
            notifier: vq.notifier(),
            queue: SpinLock::new(Queue { vq, broken: false }),
            request: Dma::alloc(ORDER).ok_or(Error::NoMemory)?,
            answer: Dma::alloc(ORDER).ok_or(Error::NoMemory)?,
            answered: WaitQueue::new(),
        });
        let handler = channel.clone();
        dev.listen(irq, Arc::new(move || handler.answered.wake_all()));
        dev.start();
        Ok(channel)
    }

    /// The name the host gave the folder.
    pub fn tag(&self) -> &str {
        &self.tag
    }

    pub fn slot(&self) -> u8 {
        self.slot
    }

    /// Sends `head` followed by `data` as one message and returns what
    /// the device answered, which is at most [`MSIZE`] bytes. The two
    /// together must fit [`MSIZE`]: the caller sizes its messages by it.
    pub fn call(&self, head: &[u8], data: &[u8]) -> Result<Vec<u8>, Broken> {
        let len = head.len() + data.len();
        if len > MSIZE {
            return Err(Broken);
        }
        let _turn = self.turn.lock();
        self.request.write(0, head);
        self.request.write(head.len(), data);
        let notify = {
            let mut queue = self.queue.lock();
            if queue.broken {
                return Err(Broken);
            }
            let segs = [
                Seg {
                    addr: self.request.phys().0,
                    len: len as u32,
                    write: false,
                },
                Seg {
                    addr: self.answer.phys().0,
                    len: MSIZE as u32,
                    write: true,
                },
            ];
            if queue.vq.queue.add(&segs).is_err() {
                queue.broken = true;
                return Err(Broken);
            }
            queue.vq.queue.needs_notify()
        };
        if notify {
            self.notifier.notify();
        }
        // A host that never answers holds whoever asked, as a disk that
        // never completes a request does: there is no safe way to use
        // the buffers again after giving up on it.
        let mut written = None;
        self.answered.wait_until(|| {
            let mut queue = self.queue.lock();
            loop {
                match queue.vq.queue.pop() {
                    Ok(Some((_, len))) => written = Some(len),
                    Ok(None) if written.is_none() && queue.vq.queue.arm() => {}
                    Ok(None) => break,
                    Err(_) => {
                        queue.broken = true;
                        break;
                    }
                }
            }
            written.is_some() || queue.broken
        });
        let Some(written) = written else {
            crate::klog!(
                "9p in slot {}: the device broke the queue's rules and is no longer used",
                self.slot
            );
            return Err(Broken);
        };
        // No more than the buffer holds, whatever the device says.
        let mut answer = vec![0u8; (written as usize).min(MSIZE)];
        self.answer.read(0, &mut answer);
        Ok(answer)
    }
}
