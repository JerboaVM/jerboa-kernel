//! The port the control channel runs over: virtio-console without
//! multiple ports (VIRTIO 1.2, section 5.3), used as two streams of bytes.
//!
//! It is not a console and nothing is attached to it. The device fills
//! buffers the driver leaves in one queue and empties the ones the driver
//! puts in the other; a thread sleeps until the interrupt that says so.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use jk_core::virtq::Seg;
use jk_hal::addr::PAGE_SIZE;
use jk_hal::dma::Dma;
use jk_hal::sync::SpinLock;

use super::pci::{Bus, Function};
use super::virtio::{Device, Error, Notifier, Vq};
use crate::sched::wait::{WaitQueue, Wake};
use crate::sync::Mutex;

/// Buffers left with the device to fill, a page each.
const RX_BUFFERS: usize = 8;
/// Entries asked of each queue.
const QUEUE: u16 = 16;
/// How long the device has to take a message. It answers in
/// microseconds; this is for the one that never does.
const SEND_NS: u64 = 5_000_000_000;

/// The device broke the queue's rules, or the driver gave the port up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Closed;

struct Rx {
    vq: Vq,
    /// The buffer each head of the queue carries.
    buffer_of: Vec<u16>,
    closed: bool,
}

struct Tx {
    vq: Vq,
    closed: bool,
}

pub struct Port {
    rx: SpinLock<Rx>,
    rx_notifier: Notifier,
    rx_buffers: Dma,
    arrived: WaitQueue,
    /// One sender at a time: a message goes out whole.
    sending: Mutex<()>,
    tx: SpinLock<Tx>,
    tx_notifier: Notifier,
    tx_buffer: Dma,
    sent: WaitQueue,
    slot: u8,
}

impl Port {
    /// Starts the driver of the console device `function`.
    pub fn start(bus: &'static Bus, function: Function) -> Result<Arc<Port>, Error> {
        let mut dev = Device::open(bus, &function)?;
        // One port, no size, no emergency write: none of the device's
        // own features. Nor the event index: a message every so often
        // gains nothing from it, and without it the device is told of
        // each one whatever it last asked for.
        dev.negotiate(0, 0)?;
        let (rx, rx_irq) = dev.queue(0, QUEUE)?;
        let (tx, tx_irq) = dev.queue(1, QUEUE)?;
        let port = Arc::new(Port {
            rx_notifier: rx.notifier(),
            rx_buffers: Dma::alloc(RX_BUFFERS.ilog2() as usize).ok_or(Error::NoMemory)?,
            rx: SpinLock::new(Rx {
                buffer_of: vec![0; rx.queue.size() as usize],
                vq: rx,
                closed: false,
            }),
            arrived: WaitQueue::new(),
            sending: Mutex::new(()),
            tx_notifier: tx.notifier(),
            tx_buffer: Dma::alloc(0).ok_or(Error::NoMemory)?,
            tx: SpinLock::new(Tx {
                vq: tx,
                closed: false,
            }),
            sent: WaitQueue::new(),
            slot: dev.slot(),
        });
        // On a machine with one wire per device both queues answer to
        // the same interrupt, and asking the device whose it was is done
        // once.
        let handler = port.clone();
        dev.listen(rx_irq, Arc::new(move || handler.interrupt()));
        if tx_irq != rx_irq {
            let handler = port.clone();
            dev.listen(tx_irq, Arc::new(move || handler.interrupt()));
        }
        {
            let mut rx = port.rx.lock();
            for buffer in 0..RX_BUFFERS as u16 {
                port.lend(&mut rx, buffer);
            }
        }
        dev.start();
        port.rx_notifier.notify();
        Ok(port)
    }

    pub fn slot(&self) -> u8 {
        self.slot
    }

    /// Something happened in one of the queues: whoever waits looks.
    fn interrupt(&self) {
        self.arrived.wake_all();
        self.sent.wake_all();
    }

    /// Leaves buffer `buffer` with the device to fill.
    fn lend(&self, rx: &mut Rx, buffer: u16) {
        let seg = Seg {
            addr: self.rx_buffers.phys().0 + u64::from(buffer) * PAGE_SIZE as u64,
            len: PAGE_SIZE as u32,
            write: true,
        };
        match rx.vq.queue.add(&[seg]) {
            Ok(head) => rx.buffer_of[head as usize] = buffer,
            // The queue has an entry for every buffer.
            Err(_) => rx.closed = true,
        }
    }

    /// Appends to `out` what the device has sent, waiting for some until
    /// `deadline` (nanoseconds since boot; `None` for ever). `Ok(0)` when
    /// the time passed first.
    fn receive(&self, out: &mut Vec<u8>, deadline: Option<u64>) -> Result<usize, Closed> {
        loop {
            let mut got = 0;
            let notify = {
                let mut rx = self.rx.lock();
                let rx = &mut *rx;
                if rx.closed {
                    return Err(Closed);
                }
                loop {
                    match rx.vq.queue.pop() {
                        Ok(Some((head, len))) => {
                            let buffer = rx.buffer_of[head as usize];
                            // No more than the buffer holds, whatever the
                            // device says it wrote.
                            let len = (len as usize).min(PAGE_SIZE);
                            let at = out.len();
                            out.resize(at + len, 0);
                            self.rx_buffers
                                .read(usize::from(buffer) * PAGE_SIZE, &mut out[at..]);
                            got += len;
                            self.lend(rx, buffer);
                        }
                        Ok(None) if got == 0 && rx.vq.queue.arm() => {}
                        Ok(None) => break,
                        Err(_) => {
                            rx.closed = true;
                            return Err(Closed);
                        }
                    }
                }
                rx.vq.queue.needs_notify()
            };
            if notify {
                self.rx_notifier.notify();
            }
            if got > 0 {
                return Ok(got);
            }
            let woken = self.arrived.wait(deadline, false, || {
                let mut rx = self.rx.lock();
                rx.closed || rx.vq.queue.arm()
            });
            if woken == Wake::TimedOut {
                return Ok(0);
            }
        }
    }

    /// Sends `bytes`, whole, and waits until the device has taken them.
    fn send(&self, bytes: &[u8]) -> Result<(), Closed> {
        let _one = self.sending.lock();
        for piece in bytes.chunks(PAGE_SIZE) {
            self.tx_buffer.write(0, piece);
            let notify = {
                let mut tx = self.tx.lock();
                if tx.closed {
                    return Err(Closed);
                }
                let seg = Seg {
                    addr: self.tx_buffer.phys().0,
                    len: piece.len() as u32,
                    write: false,
                };
                if tx.vq.queue.add(&[seg]).is_err() {
                    tx.closed = true;
                    return Err(Closed);
                }
                tx.vq.queue.needs_notify()
            };
            if notify {
                self.tx_notifier.notify();
            }
            // The one buffer is the device's until it gives it back. A
            // device that never does must not hold up whoever sends, the
            // shutdown among them: the port is given up instead.
            let mut taken = false;
            let deadline = jk_hal::time::now_ns() + SEND_NS;
            self.sent.wait(Some(deadline), false, || {
                let mut tx = self.tx.lock();
                loop {
                    match tx.vq.queue.pop() {
                        Ok(Some(_)) => taken = true,
                        Ok(None) if !taken && tx.vq.queue.arm() => {}
                        Ok(None) => break,
                        Err(_) => {
                            tx.closed = true;
                            break;
                        }
                    }
                }
                taken || tx.closed
            });
            if !taken {
                self.close();
                return Err(Closed);
            }
        }
        Ok(())
    }

    /// Gives the port up: whoever waits on it stops.
    fn close(&self) {
        self.rx.lock().closed = true;
        self.tx.lock().closed = true;
        self.interrupt();
    }
}

impl super::Stream for Port {
    fn receive(&self, out: &mut Vec<u8>, deadline: Option<u64>) -> Result<usize, Closed> {
        Port::receive(self, out, deadline)
    }

    fn send(&self, bytes: &[u8]) -> Result<(), Closed> {
        Port::send(self, bytes)
    }

    fn close(&self) {
        Port::close(self)
    }
}
