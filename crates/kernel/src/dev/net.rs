//! The network card: virtio-net (VIRTIO 1.2, section 5.1).
//!
//! The device fills pages the driver leaves in one queue and sends what
//! the driver puts in the other. A packet to send is a header, copied
//! into memory the driver keeps for it, and the pages of the socket it
//! belongs to, which the device reads where they are. A packet received
//! is handed up in the pages the device wrote.
//!
//! Checksums and the cutting of large TCP segments are left to the device
//! when it offers to do them; a device that does not is given packets of
//! the size of the wire with their checksums in place.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use jk_core::net::wire::{Mac, Sum};
use jk_core::virtq::Seg;
use jk_hal::addr::PAGE_SIZE;
use jk_hal::dma::Dma;
use jk_hal::sync::SpinLock;

use super::pci::{Bus, Function};
use super::virtio::{Device, Error, F_EVENT_IDX, Notifier, Vq};
use crate::mm::frames::Frame;
use crate::net::buf::{Bytes, Chunk};

const F_CSUM: u64 = 1 << 0;
const F_GUEST_CSUM: u64 = 1 << 1;
const F_MAC: u64 = 1 << 5;
const F_GUEST_TSO4: u64 = 1 << 7;
const F_HOST_TSO4: u64 = 1 << 11;
const F_MRG_RXBUF: u64 = 1 << 15;

/// The header before every packet, both ways.
const HDR: usize = 12;
const HDR_NEEDS_CSUM: u8 = 1;
const HDR_DATA_VALID: u8 = 2;
const GSO_TCPV4: u8 = 1;

const QUEUE: u16 = 256;
/// The largest MTU used: the jumbo frames of Jerboa's own networks. More
/// than a page, so only on a card whose packets join up buffers.
pub const MTU_MAX: usize = 9000;
/// Memory kept per entry of the send queue for the packet's headers, or
/// for the whole of a packet that is not a socket's data.
const TX_HEAD: usize = 2048;
/// Packets that wait for room in the send queue before any is dropped.
const BACKLOG: usize = 512;
/// The most pieces a packet's data may come in: sixteen pages' worth that
/// starts and ends inside a page, plus the headers.
pub const TX_PIECES: usize = 20;

/// A packet to send.
pub struct Packet {
    /// From the Ethernet header up to where `body` starts.
    pub head: Vec<u8>,
    pub body: Bytes,
    /// The size to cut the data to, for a TCP segment larger than the
    /// wire takes; 0 otherwise.
    pub gso: u16,
    /// Where the checksum to complete starts and where, from there, its
    /// field is. The field holds the sum of the pseudo header.
    pub csum: Option<(u16, u16)>,
}

/// A packet received, from the Ethernet header.
pub struct Received {
    pub data: Bytes,
    /// The device vouches for the checksum of what the packet carries.
    pub csum_ok: bool,
}

struct Rx {
    vq: Vq,
    /// The page each head of the queue carries.
    frames: Vec<Option<Frame>>,
    /// A packet of which not every buffer has come back yet.
    partial: Option<(Received, u16)>,
    broken: bool,
}

struct Tx {
    vq: Vq,
    /// What each packet in the queue holds until the device is done.
    in_flight: Vec<Option<Bytes>>,
    backlog: VecDeque<Packet>,
    broken: bool,
}

/// What a card has done since boot, for the state dump.
#[derive(Default)]
pub struct Counts {
    pub sent: AtomicU64,
    pub received: AtomicU64,
    pub interrupts: AtomicU64,
    /// Times the device was told of something in a queue.
    pub notifies: AtomicU64,
}

pub struct Nic {
    mac: Mac,
    mtu: usize,
    features: u64,
    rx: SpinLock<Rx>,
    rx_notifier: Notifier,
    tx: SpinLock<Tx>,
    tx_notifier: Notifier,
    tx_heads: Dma,
    /// Somebody waits for room in the send queue.
    tx_wanted: AtomicBool,
    counts: Arc<Counts>,
    slot: u8,
}

impl Nic {
    pub fn start(bus: &'static Bus, function: Function) -> Result<Arc<Nic>, Error> {
        let mut dev = Device::open(bus, &function)?;
        let mut wanted = F_MAC | F_CSUM | F_GUEST_CSUM | F_HOST_TSO4 | F_EVENT_IDX;
        let offered = dev.offered();
        // Large packets from the device need buffers that join up, and a
        // device that vouches for their checksums: it does not compute
        // the one of a segment it never put on a wire.
        if offered & F_MRG_RXBUF != 0 {
            wanted |= F_MRG_RXBUF;
            if offered & F_GUEST_CSUM != 0 {
                wanted |= F_GUEST_TSO4;
            }
        }
        // Cutting segments needs the checksum of each piece.
        if offered & F_CSUM == 0 {
            wanted &= !F_HOST_TSO4;
        }
        let features = dev.negotiate(wanted, F_MAC)?;
        let mut mac = [0u8; 6];
        for (i, byte) in mac.iter_mut().enumerate() {
            *byte = dev.config8(i).ok_or(Error::Config)?;
        }
        // The MTU feature is not asked for: once taken, the device's word
        // binds what is sent, and Spark states 1500 on links that carry
        // jumbo frames. The network's MTU is the host's to say, in the
        // control channel; the card only bounds what it can receive.
        let mtu = if features & F_MRG_RXBUF != 0 {
            MTU_MAX
        } else {
            1500
        };
        let (rx, rx_irq) = dev.queue(0, QUEUE)?;
        let (tx, tx_irq) = dev.queue(1, QUEUE)?;
        let tx_size = tx.queue.size() as usize;
        let head_pages = (tx_size * TX_HEAD).div_ceil(PAGE_SIZE).next_power_of_two();
        let nic = Arc::new(Nic {
            mac,
            mtu,
            features,
            rx_notifier: rx.notifier(),
            rx: SpinLock::new(Rx {
                frames: (0..rx.queue.size()).map(|_| None).collect(),
                vq: rx,
                partial: None,
                broken: false,
            }),
            tx_notifier: tx.notifier(),
            tx_heads: Dma::alloc(head_pages.ilog2() as usize).ok_or(Error::NoMemory)?,
            tx: SpinLock::new(Tx {
                in_flight: (0..tx_size).map(|_| None).collect(),
                vq: tx,
                backlog: VecDeque::new(),
                broken: false,
            }),
            tx_wanted: AtomicBool::new(false),
            counts: Arc::new(Counts::default()),
            slot: dev.slot(),
        });
        let counts = nic.counts.clone();
        let interrupt = Arc::new(move || {
            counts.interrupts.fetch_add(1, Ordering::Relaxed);
            crate::net::wake();
        });
        dev.listen(rx_irq, interrupt.clone());
        if tx_irq != rx_irq {
            dev.listen(tx_irq, interrupt);
        }
        nic.refill();
        dev.start();
        nic.rx_notifier.notify();
        Ok(nic)
    }

    pub fn slot(&self) -> u8 {
        self.slot
    }

    pub fn mac(&self) -> Mac {
        self.mac
    }

    /// The largest MTU this card can receive.
    pub fn mtu_max(&self) -> usize {
        self.mtu
    }

    pub fn counts(&self) -> &Counts {
        &self.counts
    }

    fn notify(&self, notifier: &Notifier) {
        self.counts.notifies.fetch_add(1, Ordering::Relaxed);
        notifier.notify();
    }

    /// Whether the device computes the checksums of what it is given.
    pub fn checksums(&self) -> bool {
        self.features & F_CSUM != 0
    }

    /// Whether the device cuts TCP segments larger than the wire takes.
    pub fn segments(&self) -> bool {
        self.features & F_HOST_TSO4 != 0
    }

    /// Leaves the device a page for every free entry of the receive
    /// queue. Without memory it leaves fewer, and is called again.
    pub fn refill(&self) {
        let notify = {
            let mut rx = self.rx.lock();
            let rx = &mut *rx;
            while rx.vq.queue.free() > 0 && !rx.broken {
                let Some(frame) = Frame::alloc() else { break };
                let seg = Seg {
                    addr: frame.addr().0,
                    len: PAGE_SIZE as u32,
                    write: true,
                };
                match rx.vq.queue.add(&[seg]) {
                    Ok(head) => rx.frames[head as usize] = Some(frame),
                    Err(_) => break,
                }
            }
            rx.vq.queue.needs_notify()
        };
        if notify {
            self.notify(&self.rx_notifier);
        }
    }

    /// Takes up to `max` packets the device has received.
    pub fn receive(&self, max: usize, out: &mut Vec<Received>) {
        let mut rx = self.rx.lock();
        let rx = &mut *rx;
        let merged = self.features & F_MRG_RXBUF != 0;
        let before = out.len();
        while out.len() < max && !rx.broken {
            let (head, len) = match rx.vq.queue.pop() {
                Ok(Some(done)) => done,
                Ok(None) => break,
                Err(_) => {
                    rx.broken = true;
                    crate::klog!(
                        "net: the device broke the receive queue's rules and is no longer used"
                    );
                    break;
                }
            };
            let Some(frame) = rx.frames[head as usize].take() else {
                continue;
            };
            // No more than the page holds, whatever the device says.
            let len = (len as usize).min(PAGE_SIZE);
            match rx.partial.take() {
                Some((mut packet, left)) => {
                    packet.data.push(Chunk::new(frame, 0, len));
                    if left > 1 {
                        rx.partial = Some((packet, left - 1));
                    } else {
                        out.push(packet);
                    }
                }
                None => {
                    if len < HDR {
                        continue;
                    }
                    let mut hdr = [0u8; HDR];
                    jk_hal::frame::read(frame.addr(), 0, &mut hdr);
                    let buffers = if merged {
                        u16::from_le_bytes([hdr[10], hdr[11]])
                    } else {
                        1
                    };
                    let mut data = Bytes::new();
                    data.push(Chunk::new(frame, HDR, len - HDR));
                    let packet = Received {
                        data,
                        csum_ok: hdr[0] & (HDR_NEEDS_CSUM | HDR_DATA_VALID) != 0,
                    };
                    // A packet never spans more buffers than 64 KiB take.
                    match buffers {
                        1 => out.push(packet),
                        2..=17 => rx.partial = Some((packet, buffers - 1)),
                        _ => {}
                    }
                }
            }
        }
        self.counts
            .received
            .fetch_add((out.len() - before) as u64, Ordering::Relaxed);
    }

    /// Asks for an interrupt at the next packet. Whether one is already
    /// there: the caller then receives instead of waiting.
    pub fn arm(&self) -> bool {
        let mut rx = self.rx.lock();
        !rx.broken && rx.vq.queue.arm()
    }

    fn head_at(head: u16) -> usize {
        usize::from(head) * TX_HEAD
    }

    /// Puts `p` in the send queue. `Err` gives it back: no room.
    fn enqueue(&self, tx: &mut Tx, mut p: Packet) -> Result<(), Packet> {
        if HDR + p.head.len() > TX_HEAD {
            // A datagram built whole: what does not fit in the header's
            // room goes in pages, ahead of the rest.
            let tail = p.head.split_off(TX_HEAD - HDR);
            for piece in tail.rchunks(PAGE_SIZE) {
                let Some(chunk) = Chunk::copy_of(piece) else {
                    return Ok(());
                };
                p.body.push_front(chunk);
            }
        }
        let pieces = 1 + p.body.chunks().count();
        if pieces > TX_PIECES {
            // Nothing this kernel builds; dropping it beats sending part.
            return Ok(());
        }
        if pieces > usize::from(tx.vq.queue.free()) {
            return Err(p);
        }
        let mut hdr = [0u8; HDR];
        if let Some((start, offset)) = p.csum {
            if self.checksums() {
                hdr[0] = HDR_NEEDS_CSUM;
                hdr[6..8].copy_from_slice(&start.to_le_bytes());
                hdr[8..10].copy_from_slice(&offset.to_le_bytes());
            } else {
                let (start, field) = (usize::from(start), usize::from(start + offset));
                let sum = p.body.sum(Sum::new().add(&p.head[start..])).finish();
                p.head[field..field + 2].copy_from_slice(&sum.to_be_bytes());
            }
        }
        if p.gso != 0 && p.body.len() > usize::from(p.gso) {
            hdr[1] = GSO_TCPV4;
            hdr[2..4].copy_from_slice(&(p.head.len() as u16).to_le_bytes());
            hdr[4..6].copy_from_slice(&p.gso.to_le_bytes());
        }
        let head = tx.vq.queue.next_head();
        let at = Self::head_at(head);
        self.tx_heads.write(at, &hdr);
        self.tx_heads.write(at + HDR, &p.head);
        let mut segs = [Seg {
            addr: 0,
            len: 0,
            write: false,
        }; TX_PIECES];
        segs[0] = Seg {
            addr: self.tx_heads.phys().0 + at as u64,
            len: (HDR + p.head.len()) as u32,
            write: false,
        };
        for (seg, chunk) in segs[1..].iter_mut().zip(p.body.chunks()) {
            *seg = Seg {
                addr: chunk.addr(),
                len: chunk.len() as u32,
                write: false,
            };
        }
        match tx.vq.queue.add(&segs[..pieces]) {
            Ok(head) => {
                tx.in_flight[head as usize] = Some(p.body);
                self.counts.sent.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => tx.broken = true,
        }
        Ok(())
    }

    /// Takes back what the device has sent.
    fn reclaim(&self, tx: &mut Tx) {
        loop {
            match tx.vq.queue.pop() {
                Ok(Some((head, _))) => tx.in_flight[head as usize] = None,
                Ok(None) => break,
                Err(_) => {
                    tx.broken = true;
                    crate::klog!(
                        "net: the device broke the send queue's rules and is no longer used"
                    );
                    break;
                }
            }
        }
    }

    /// Sends `p`, or keeps it for when the queue has room.
    pub fn transmit(&self, p: Packet) {
        let notify = {
            let mut tx = self.tx.lock();
            let tx = &mut *tx;
            if tx.broken {
                return;
            }
            self.reclaim(tx);
            let waiting = if tx.backlog.is_empty() {
                self.enqueue(tx, p).err()
            } else {
                Some(p)
            };
            if let Some(p) = waiting {
                if tx.backlog.len() < BACKLOG {
                    tx.backlog.push_back(p);
                }
                self.want_room(tx);
            }
            tx.vq.queue.needs_notify()
        };
        if notify {
            self.notify(&self.tx_notifier);
        }
    }

    fn want_room(&self, tx: &mut Tx) {
        self.tx_wanted.store(true, Ordering::Release);
        if tx.vq.queue.arm() {
            crate::net::wake();
        }
    }

    /// How many packets of data the send queue takes now. With none, the
    /// caller is told when there is room again ([`Nic::service`] says so).
    pub fn room(&self) -> usize {
        let mut tx = self.tx.lock();
        let tx = &mut *tx;
        self.reclaim(tx);
        if !tx.backlog.is_empty() {
            self.want_room(tx);
            return 0;
        }
        let room = usize::from(tx.vq.queue.free()) / TX_PIECES;
        if room == 0 {
            self.want_room(tx);
        }
        room
    }

    /// Called by the network thread: takes back what was sent and sends
    /// what waited. Whether whoever asked for room should try again.
    pub fn service(&self) -> bool {
        if !self.tx_wanted.swap(false, Ordering::AcqRel) {
            return false;
        }
        let notify = {
            let mut tx = self.tx.lock();
            let tx = &mut *tx;
            self.reclaim(tx);
            while let Some(p) = tx.backlog.pop_front() {
                if let Err(p) = self.enqueue(tx, p) {
                    tx.backlog.push_front(p);
                    self.want_room(tx);
                    break;
                }
            }
            if usize::from(tx.vq.queue.free()) < TX_PIECES {
                self.want_room(tx);
            }
            tx.vq.queue.needs_notify()
        };
        if notify {
            self.notify(&self.tx_notifier);
        }
        true
    }
}
