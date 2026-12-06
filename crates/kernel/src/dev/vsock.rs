//! The control channel over virtio-vsock (VIRTIO 1.2, section 5.10), for
//! a VMM without a console device: Firecracker.
//!
//! The kernel opens one stream connection to a port of the host and uses
//! it as the console port is used, two streams of bytes. What a packet
//! means and how much each side may send is `jk_core::vsock`; this module
//! moves the packets. A thread that waits for data or for room looks at
//! the queue itself, so whatever arrives is taken in by whoever waits.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use jk_core::virtq::Seg;
use jk_core::vsock::{Conn, Event, HEADER_LEN, Header, State};
use jk_hal::addr::PAGE_SIZE;
use jk_hal::dma::Dma;
use jk_hal::sync::SpinLock;

use super::Stream as _;
use super::pci::{Bus, Function};
use super::port::Closed;
use super::virtio::{Device, Error, Notifier, Vq};
use crate::sched::wait::{WaitQueue, Wake};
use crate::sync::Mutex;

/// The port of the host the control channel is on ("JKCT").
pub const CONTROL_PORT: u32 = 0x4a4b_4354;
/// The guest's end of it: any port does, there is one connection.
const LOCAL_PORT: u32 = 1024;

/// Buffers left with the device to fill, a page each.
const RX_BUFFERS: usize = 8;
/// Entries asked of each queue: a packet takes two.
const QUEUE: u16 = 32;
/// Where the data of a packet goes in its page, after the header.
const DATA_AT: usize = 64;
/// Most data in one packet.
const DATA_MAX: usize = PAGE_SIZE - DATA_AT;
/// Bytes from the host held until they are read: the room the host is
/// told the guest has.
const INBOX: usize = 64 << 10;
/// Events the device may report at once; it has one kind.
const EVENTS: u16 = 4;
/// How long the host has to accept the connection, and then to take a
/// packet or make room. It answers in microseconds; this is for the one
/// that never does.
const ANSWER_NS: u64 = 5_000_000_000;

struct Rx {
    vq: Vq,
    events: Vq,
    conn: Conn,
    /// What the host sent that nobody read yet.
    inbox: VecDeque<u8>,
    /// One packet, copied out of its page.
    scratch: Vec<u8>,
    /// The buffer each head of the queue carries.
    buffer_of: Vec<u16>,
    /// The driver gave the connection up, or the device broke the rules.
    broken: bool,
}

impl Rx {
    fn closed(&self) -> bool {
        self.broken || self.conn.state() == State::Closed
    }
}

struct Tx {
    vq: Vq,
    broken: bool,
}

pub struct Socket {
    rx: SpinLock<Rx>,
    rx_notifier: Notifier,
    event_notifier: Notifier,
    rx_buffers: Dma,
    event_buffers: Dma,
    arrived: WaitQueue,
    /// One sender at a time: a message goes out whole and in order.
    sending: Mutex<()>,
    tx: SpinLock<Tx>,
    tx_notifier: Notifier,
    tx_buffer: Dma,
    sent: WaitQueue,
}

impl Socket {
    /// Starts the driver of the vsock device `function` and connects to
    /// the control port of the host.
    pub fn start(bus: &'static Bus, function: Function) -> Result<Arc<Socket>, Error> {
        let mut dev = Device::open(bus, &function)?;
        dev.negotiate(0, 0)?;
        let guest_cid = dev.config64(0).ok_or(Error::Features)?;
        let (rx, rx_irq) = dev.queue(0, QUEUE)?;
        let (tx, tx_irq) = dev.queue(1, QUEUE)?;
        let (events, event_irq) = dev.queue(2, EVENTS)?;
        let socket = Arc::new(Socket {
            rx_notifier: rx.notifier(),
            event_notifier: events.notifier(),
            rx_buffers: Dma::alloc(RX_BUFFERS.ilog2() as usize).ok_or(Error::NoMemory)?,
            event_buffers: Dma::alloc(0).ok_or(Error::NoMemory)?,
            rx: SpinLock::new(Rx {
                buffer_of: vec![0; rx.queue.size() as usize],
                vq: rx,
                events,
                conn: Conn::new(guest_cid, LOCAL_PORT, CONTROL_PORT, INBOX as u32),
                inbox: VecDeque::new(),
                scratch: Vec::with_capacity(HEADER_LEN + DATA_MAX),
                broken: false,
            }),
            arrived: WaitQueue::new(),
            sending: Mutex::new(()),
            tx_notifier: tx.notifier(),
            tx_buffer: Dma::alloc(0).ok_or(Error::NoMemory)?,
            tx: SpinLock::new(Tx {
                vq: tx,
                broken: false,
            }),
            sent: WaitQueue::new(),
        });
        let mut irqs: Vec<u32> = Vec::new();
        for irq in [rx_irq, tx_irq, event_irq] {
            if !irqs.contains(&irq) {
                irqs.push(irq);
                let handler = socket.clone();
                dev.listen(irq, Arc::new(move || handler.interrupt()));
            }
        }
        {
            let mut rx = socket.rx.lock();
            for buffer in 0..RX_BUFFERS as u16 {
                socket.lend(&mut rx, buffer);
            }
            for event in 0..EVENTS {
                let seg = Seg {
                    addr: socket.event_buffers.phys().0 + u64::from(event) * 8,
                    len: 8,
                    write: true,
                };
                if rx.events.queue.add(&[seg]).is_err() {
                    rx.broken = true;
                }
            }
        }
        dev.start();
        socket.rx_notifier.notify();
        socket.event_notifier.notify();
        socket.connect().map_err(|_| Error::Queue)?;
        Ok(socket)
    }

    fn interrupt(&self) {
        self.arrived.wake_all();
        self.sent.wake_all();
    }

    /// Leaves buffer `buffer` with the device to fill: the header at the
    /// start of its page and the data after it, in two pieces as the
    /// oldest devices want.
    fn lend(&self, rx: &mut Rx, buffer: u16) {
        let page = self.rx_buffers.phys().0 + u64::from(buffer) * PAGE_SIZE as u64;
        let segs = [
            Seg {
                addr: page,
                len: HEADER_LEN as u32,
                write: true,
            },
            Seg {
                addr: page + DATA_AT as u64,
                len: DATA_MAX as u32,
                write: true,
            },
        ];
        match rx.vq.queue.add(&segs) {
            Ok(head) => rx.buffer_of[head as usize] = buffer,
            // The queue has room for every buffer.
            Err(_) => rx.broken = true,
        }
    }

    /// Takes in what the device has sent. Returns whether the device must
    /// hear of buffers given back.
    fn poll(&self, rx: &mut Rx) -> bool {
        let mut notify = false;
        loop {
            match rx.vq.queue.pop() {
                Ok(Some((head, len))) => {
                    let buffer = rx.buffer_of[head as usize];
                    let at = usize::from(buffer) * PAGE_SIZE;
                    // No more than the buffer holds, whatever the device
                    // says it wrote.
                    let len = (len as usize).min(HEADER_LEN + DATA_MAX);
                    rx.scratch.clear();
                    rx.scratch.resize(len, 0);
                    let header = len.min(HEADER_LEN);
                    self.rx_buffers.read(at, &mut rx.scratch[..header]);
                    self.rx_buffers
                        .read(at + DATA_AT, &mut rx.scratch[header..]);
                    let Rx {
                        conn,
                        scratch,
                        inbox,
                        ..
                    } = &mut *rx;
                    if let Event::Data(start, end) = conn.receive(scratch) {
                        inbox.extend(&scratch[start..end]);
                    }
                    self.lend(rx, buffer);
                    notify = true;
                }
                Ok(None) if rx.vq.queue.arm() => {}
                Ok(None) => break,
                Err(_) => {
                    rx.broken = true;
                    break;
                }
            }
        }
        // The one event there is says the connection is gone: the VM was
        // restored from a snapshot, or the device was reset.
        match rx.events.queue.pop() {
            Ok(None) => {
                rx.events.queue.arm();
            }
            Ok(Some(_)) | Err(_) => rx.broken = true,
        }
        notify && rx.vq.queue.needs_notify()
    }

    /// Sends the request and waits for the host to accept it.
    fn connect(&self) -> Result<(), Closed> {
        let request = self.rx.lock().conn.request();
        self.transmit(&request, &[])?;
        let deadline = jk_hal::time::now_ns() + ANSWER_NS;
        self.wait_for(deadline, |rx| rx.conn.state() != State::Connecting);
        let rx = self.rx.lock();
        if rx.closed() || rx.conn.state() != State::Open {
            return Err(Closed);
        }
        Ok(())
    }

    /// Waits until `ready` says so of what arrived, or until `deadline`.
    fn wait_for(&self, deadline: u64, mut ready: impl FnMut(&Rx) -> bool) -> Wake {
        self.arrived.wait(Some(deadline), false, || {
            let (done, notify) = {
                let mut rx = self.rx.lock();
                let notify = self.poll(&mut rx);
                (rx.closed() || ready(&rx), notify)
            };
            if notify {
                self.rx_notifier.notify();
            }
            done
        })
    }

    /// Puts one packet in the queue and waits until the device has taken
    /// it. The caller holds `sending`, or is alone.
    fn transmit(&self, header: &Header, data: &[u8]) -> Result<(), Closed> {
        debug_assert!(data.len() <= DATA_MAX);
        self.tx_buffer.write(0, &header.encode());
        self.tx_buffer.write(DATA_AT, data);
        let page = self.tx_buffer.phys().0;
        let notify = {
            let mut tx = self.tx.lock();
            if tx.broken {
                return Err(Closed);
            }
            let header_seg = Seg {
                addr: page,
                len: HEADER_LEN as u32,
                write: false,
            };
            let data_seg = Seg {
                addr: page + DATA_AT as u64,
                len: data.len() as u32,
                write: false,
            };
            let added = if data.is_empty() {
                tx.vq.queue.add(&[header_seg])
            } else {
                tx.vq.queue.add(&[header_seg, data_seg])
            };
            if added.is_err() {
                tx.broken = true;
                return Err(Closed);
            }
            tx.vq.queue.needs_notify()
        };
        if notify {
            self.tx_notifier.notify();
        }
        // The one buffer is the device's until it gives it back. A device
        // that never does must not hold up whoever sends, the shutdown
        // among them: the connection is given up instead.
        let mut taken = false;
        let deadline = jk_hal::time::now_ns() + ANSWER_NS;
        self.sent.wait(Some(deadline), false, || {
            let mut tx = self.tx.lock();
            loop {
                match tx.vq.queue.pop() {
                    Ok(Some(_)) => taken = true,
                    Ok(None) if !taken && tx.vq.queue.arm() => {}
                    Ok(None) => break,
                    Err(_) => {
                        tx.broken = true;
                        break;
                    }
                }
            }
            taken || tx.broken
        });
        if !taken {
            self.close();
            return Err(Closed);
        }
        Ok(())
    }

    /// Tells the host of the room freed, if it should hear of it.
    fn give_credit(&self) -> Result<(), Closed> {
        let _one = self.sending.lock();
        let update = {
            let mut rx = self.rx.lock();
            if !rx.conn.credit_due() {
                return Ok(());
            }
            rx.conn.credit_update()
        };
        self.transmit(&update, &[])
    }
}

impl super::Stream for Socket {
    fn receive(&self, out: &mut Vec<u8>, deadline: Option<u64>) -> Result<usize, Closed> {
        loop {
            let (got, notify) = {
                let mut rx = self.rx.lock();
                let notify = self.poll(&mut rx);
                let got = rx.inbox.len();
                if got == 0 && rx.closed() {
                    return Err(Closed);
                }
                out.extend(rx.inbox.drain(..));
                rx.conn.consumed(got);
                (got, notify)
            };
            if notify {
                self.rx_notifier.notify();
            }
            if got > 0 {
                self.give_credit()?;
                return Ok(got);
            }
            let woken = self.arrived.wait(deadline, false, || {
                let mut rx = self.rx.lock();
                rx.closed() || !rx.inbox.is_empty() || rx.vq.queue.arm()
            });
            if woken == Wake::TimedOut {
                return Ok(0);
            }
        }
    }

    fn send(&self, bytes: &[u8]) -> Result<(), Closed> {
        let _one = self.sending.lock();
        let mut rest = bytes;
        let mut asked = false;
        while !rest.is_empty() {
            let header = {
                let mut rx = self.rx.lock();
                let notify = self.poll(&mut rx);
                if notify {
                    self.rx_notifier.notify();
                }
                if rx.closed() {
                    return Err(Closed);
                }
                let room = rx.conn.send_room().min(DATA_MAX).min(rest.len());
                if room > 0 {
                    asked = false;
                    Some(rx.conn.data(room))
                } else if asked {
                    None
                } else {
                    asked = true;
                    let request = rx.conn.credit_request();
                    drop(rx);
                    self.transmit(&request, &[])?;
                    continue;
                }
            };
            match header {
                Some(header) => {
                    let (piece, tail) = rest.split_at(header.len as usize);
                    self.transmit(&header, piece)?;
                    rest = tail;
                }
                None => {
                    // The host keeps no room: it reads nothing. Wait for
                    // it as for a device that does not take a packet.
                    let deadline = jk_hal::time::now_ns() + ANSWER_NS;
                    if self.wait_for(deadline, |rx| rx.conn.send_room() > 0) == Wake::TimedOut {
                        self.close();
                        return Err(Closed);
                    }
                }
            }
        }
        Ok(())
    }

    fn close(&self) {
        self.rx.lock().broken = true;
        self.tx.lock().broken = true;
        self.interrupt();
    }
}
