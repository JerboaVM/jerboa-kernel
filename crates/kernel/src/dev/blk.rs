//! The disk driver: virtio-blk.
//!
//! A request is a header, the data and a status byte the device writes
//! (VIRTIO 1.2, section 5.2). A thread hands requests to the device and
//! sleeps until the interrupt that says they are done; it can hand over
//! several before it waits, which is how writeback keeps the device busy.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};

use jk_core::block::{BlockDevice, IoError, SECTOR, check_range};
use jk_core::virtq::Seg;
use jk_hal::addr::PAGE_SIZE;
use jk_hal::dma::Dma;
use jk_hal::sync::SpinLock;

use super::pci::{Bus, Function};
use super::virtio::{self, Device, Error, Notifier, Vq};
use crate::klog;
use crate::sched::wait::WaitQueue;

/// The device says how many pieces a request may have.
const F_SEG_MAX: u64 = 1 << 2;
const F_RO: u64 = 1 << 5;
const F_FLUSH: u64 = 1 << 9;
const F_DISCARD: u64 = 1 << 13;

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_DISCARD: u32 = 11;

const S_OK: u8 = 0;
const S_UNSUPPORTED: u8 = 2;
/// What a request that never reached the device ends with.
const S_BROKEN: u8 = 0xff;

// The device's configuration.
const CONFIG_CAPACITY: usize = 0;
const CONFIG_SEG_MAX: usize = 12;
const CONFIG_MAX_DISCARD_SECTORS: usize = 36;

/// Per request, in memory shared with the device: the header (16 bytes),
/// the range of a discard (16) and the status (1).
const SLOT: usize = 64;
const SLOT_RANGE: usize = 16;
const SLOT_STATUS: usize = 32;

/// Most pieces of memory one request carries.
pub const PIECES_MAX: usize = 32;
/// The largest piece of a request made through a copy: 2^5 pages.
const BOUNCE_ORDER: usize = 5;
/// What travels between the header and the status of a request.
#[derive(Clone, Copy)]
enum Payload<'a> {
    None,
    /// Pieces of memory, each a physical address and a length, that the
    /// device reads or writes one after the other.
    Pieces(&'a [(u64, u32)]),
    /// `len` bytes at a physical address: read or written by the device.
    Data {
        addr: u64,
        len: u32,
    },
    /// The range of a discard.
    Range {
        sector: u64,
        sectors: u32,
    },
}

struct State {
    vq: Vq,
    /// Slots no request uses. A slot is a request's share of `slots`; it
    /// outlives the request's place in the queue, which the device frees
    /// for reuse before the thread that waits has read the status.
    free: Vec<u16>,
    /// The slot of the request each head of the queue carries.
    slot_of: Vec<u16>,
    /// The status of each finished request nobody has collected, by slot.
    done: Vec<Option<u8>>,
    /// The device broke the queue's rules: nothing more goes to it.
    broken: bool,
}

pub struct Disk {
    state: SpinLock<State>,
    notifier: Notifier,
    /// One per slot: the thread that waits for that request.
    waiters: Vec<WaitQueue>,
    /// Threads that wait for room in the queue.
    room: WaitQueue,
    slots: Dma,
    sectors: u64,
    read_only: bool,
    flush: bool,
    /// Sectors one discard may cover; 0 without discard.
    discard_max: u32,
    /// Pieces of memory a request may carry here: what the queue holds.
    pieces: usize,
    slot: u8,
    /// Requests handed to the device: reads, writes, flushes.
    counts: [AtomicU64; 3],
    /// A write or a discard was handed to the device since boot.
    changed: AtomicBool,
}

/// Most entries of a disk's queue: what `disk.queue=` on the command line
/// lowers.
static QUEUE_LIMIT: AtomicU16 = AtomicU16::new(jk_core::virtq::MAX_SIZE);

/// Makes disks started from here on use a queue of at most `entries`
/// entries. A request takes at least three, so nothing below four is
/// accepted.
pub fn limit_queue(entries: u16) {
    if entries >= 4 {
        QUEUE_LIMIT.store(entries, Ordering::Relaxed);
    }
}

/// A request handed to the device and not yet collected.
#[must_use = "a request must be waited for: its buffers are the device's until then"]
pub struct Ticket(u16);

impl Disk {
    /// Starts the driver of the block device `function`.
    pub fn start(bus: &'static Bus, function: Function) -> Result<Arc<Disk>, Error> {
        let mut dev = Device::open(bus, &function)?;
        let features = dev.negotiate(
            virtio::F_EVENT_IDX | F_SEG_MAX | F_RO | F_FLUSH | F_DISCARD,
            0,
        )?;
        // A device that does not say takes one piece of data a request,
        // as Linux assumes: Firecracker reads the descriptor after the
        // first piece as the status and refuses the request.
        let seg_max = if features & F_SEG_MAX != 0 {
            dev.config32(CONFIG_SEG_MAX).unwrap_or(1).max(1) as usize
        } else {
            1
        };
        let sectors = dev.config64(CONFIG_CAPACITY).ok_or(Error::Config)?;
        let discard_max = if features & F_DISCARD != 0 {
            dev.config32(CONFIG_MAX_DISCARD_SECTORS).unwrap_or(0)
        } else {
            0
        };
        let (vq, irq) = dev.queue(0, QUEUE_LIMIT.load(Ordering::Relaxed))?;
        // A request takes at least two entries of the queue.
        let size = vq.queue.size() as usize;
        let requests = (size / 2).max(1);
        let order = (requests * SLOT)
            .div_ceil(PAGE_SIZE)
            .next_power_of_two()
            .ilog2() as usize;
        let disk = Arc::new(Disk {
            notifier: vq.notifier(),
            state: SpinLock::new(State {
                vq,
                free: (0..requests as u16).rev().collect(),
                slot_of: vec![0; size],
                done: vec![None; requests],
                broken: false,
            }),
            waiters: (0..requests).map(|_| WaitQueue::new()).collect(),
            room: WaitQueue::new(),
            slots: Dma::alloc(order).ok_or(Error::NoMemory)?,
            sectors,
            read_only: features & F_RO != 0,
            flush: features & F_FLUSH != 0,
            discard_max,
            pieces: PIECES_MAX.min(seg_max).min(size.saturating_sub(2)).max(1),
            slot: dev.slot(),
            counts: [const { AtomicU64::new(0) }; 3],
            changed: AtomicBool::new(false),
        });
        let handler = disk.clone();
        dev.listen(irq, Arc::new(move || handler.interrupt()));
        dev.start();
        Ok(disk)
    }

    pub fn sectors(&self) -> u64 {
        self.sectors
    }

    /// The PCI slot of the device.
    pub fn slot(&self) -> u8 {
        self.slot
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// The device finished something.
    fn interrupt(&self) {
        loop {
            let mut finished = [0u16; 32];
            let mut count = 0;
            // Whether to come back for more once these are woken.
            let mut again = false;
            let broken = {
                let mut state = self.state.lock();
                let state = &mut *state;
                if state.broken {
                    return;
                }
                loop {
                    match state.vq.queue.pop() {
                        Ok(Some((head, _))) => {
                            let slot = state.slot_of[head as usize];
                            let status = self.slots.read_u8(slot as usize * SLOT + SLOT_STATUS);
                            state.done[slot as usize] = Some(status);
                            finished[count] = slot;
                            count += 1;
                            if count == finished.len() {
                                again = true;
                                break;
                            }
                        }
                        // Ask for the next interrupt, and look once more
                        // in case a request finished just before.
                        Ok(None) if state.vq.queue.arm() => {}
                        Ok(None) => break,
                        Err(_) => {
                            state.broken = true;
                            break;
                        }
                    }
                }
                state.broken
            };
            // Wake without the lock: the woken threads take it.
            for &slot in &finished[..count] {
                self.waiters[slot as usize].wake_all();
            }
            // A finished request gave its entries of the queue back, and
            // a request may be waiting for exactly those.
            if count > 0 {
                self.room.wake_all();
            }
            if broken {
                klog!(
                    "disk in slot {}: the device broke the queue's rules and is no longer used",
                    self.slot
                );
                self.waiters.iter().for_each(WaitQueue::wake_all);
                self.room.wake_all();
                return;
            }
            if !again {
                return;
            }
        }
    }

    /// Hands a request to the device, waiting for room in the queue. The
    /// memory of a [`Payload::Data`] is the device's until [`Disk::wait`]
    /// returns for the ticket.
    ///
    /// Not for a thread that holds tickets: the room it waits for may be
    /// what it holds. That is what [`Disk::offer`] is for.
    fn submit(&self, kind: u32, sector: u64, payload: Payload) -> Result<Ticket, IoError> {
        loop {
            if let Some(ticket) = self.offer(kind, sector, payload)? {
                return Ok(ticket);
            }
            let wanted = Self::entries(payload);
            self.room.wait_until(|| {
                let state = self.state.lock();
                state.broken
                    || (usize::from(state.vq.queue.free()) >= wanted && !state.free.is_empty())
            });
        }
    }

    /// Entries of the queue a request takes: header, payload and status.
    fn entries(payload: Payload) -> usize {
        match payload {
            Payload::None => 2,
            Payload::Pieces(pieces) => 2 + pieces.len(),
            _ => 3,
        }
    }

    /// Hands a request to the device if the queue has room for it now:
    /// `None` if it has not.
    fn offer(&self, kind: u32, sector: u64, payload: Payload) -> Result<Option<Ticket>, IoError> {
        if let Payload::Pieces(pieces) = payload
            && (pieces.is_empty() || pieces.len() > self.pieces)
        {
            return Err(IoError::OutOfRange);
        }
        let wanted = Self::entries(payload);
        {
            let mut state = self.state.lock();
            if state.broken {
                return Err(IoError::Device);
            }
            if usize::from(state.vq.queue.free()) >= wanted && !state.free.is_empty() {
                let slot = state.free.pop().unwrap_or_default();
                let at = slot as usize * SLOT;
                let base = self.slots.phys().0 + at as u64;
                self.slots.write_u32(at, kind);
                self.slots.write_u32(at + 4, 0);
                self.slots.write_u64(at + 8, sector);
                self.slots.write_u8(at + SLOT_STATUS, S_BROKEN);
                let header = Seg {
                    addr: base,
                    len: 16,
                    write: false,
                };
                let status = Seg {
                    addr: base + SLOT_STATUS as u64,
                    len: 1,
                    write: true,
                };
                let mut segs = [header; PIECES_MAX + 2];
                let mut count = 1;
                match payload {
                    Payload::None => {}
                    // The device writes the data of a read.
                    Payload::Data { addr, len } => {
                        segs[count] = Seg {
                            addr,
                            len,
                            write: kind == T_IN,
                        };
                        count += 1;
                    }
                    Payload::Pieces(pieces) => {
                        for &(addr, len) in pieces {
                            segs[count] = Seg {
                                addr,
                                len,
                                write: kind == T_IN,
                            };
                            count += 1;
                        }
                    }
                    Payload::Range { sector, sectors } => {
                        self.slots.write_u64(at + SLOT_RANGE, sector);
                        self.slots.write_u32(at + SLOT_RANGE + 8, sectors);
                        self.slots.write_u32(at + SLOT_RANGE + 12, 0);
                        segs[count] = Seg {
                            addr: base + SLOT_RANGE as u64,
                            len: 16,
                            write: false,
                        };
                        count += 1;
                    }
                }
                segs[count] = status;
                let added = state.vq.queue.add(&segs[..=count]);
                let Ok(head) = added else {
                    // Room was checked: the request itself is unusable.
                    state.free.push(slot);
                    return Err(IoError::Device);
                };
                state.slot_of[head as usize] = slot;
                state.done[slot as usize] = None;
                let tell = state.vq.queue.needs_notify();
                drop(state);
                if kind == T_OUT || kind == T_DISCARD {
                    self.changed.store(true, Ordering::Release);
                }
                if let Some(count) = match kind {
                    T_IN => Some(0),
                    T_OUT => Some(1),
                    T_FLUSH => Some(2),
                    _ => None,
                } {
                    self.counts[count].fetch_add(1, Ordering::Relaxed);
                }
                if tell {
                    self.notifier.notify();
                }
                return Ok(Some(Ticket(slot)));
            }
        }
        Ok(None)
    }

    /// Waits for a request and says how it ended.
    fn wait(&self, ticket: Ticket) -> Result<(), IoError> {
        let slot = ticket.0;
        let mut status = None;
        self.waiters[slot as usize].wait_until(|| {
            let mut state = self.state.lock();
            status = state.done[slot as usize].take();
            if status.is_some() {
                state.free.push(slot);
            }
            // A broken queue returns nothing more: its slots stay taken,
            // because the device may still write to them.
            status.is_some() || state.broken
        });
        // Everyone who waits for room looks again: they do not all wait
        // for the same amount of it.
        if status.is_some() {
            self.room.wake_all();
        }
        match status {
            Some(S_OK) => Ok(()),
            Some(S_UNSUPPORTED) => Err(IoError::Unsupported),
            _ => Err(IoError::Device),
        }
    }

    /// Requests handed to the device since boot: reads, writes and
    /// flushes.
    pub fn counts(&self) -> [u64; 3] {
        [0, 1, 2].map(|i| self.counts[i].load(Ordering::Relaxed))
    }

    /// Pieces of memory one request of [`Disk::begin`] may carry.
    pub fn pieces_max(&self) -> usize {
        self.pieces
    }

    /// Hands the device a read or a write of memory the caller owns: page
    /// cache frames, with no copy. `pieces` are physical addresses and
    /// lengths in bytes, whole sectors each. The memory is the device's
    /// until [`Disk::finish`] returns for the ticket, and for good if
    /// that fails and [`Disk::is_broken`]: it must then never be freed.
    ///
    /// Returns `None` if the queue has no room now. A caller that holds
    /// tickets finishes one and tries again, since the room it lacks may
    /// be its own; one that holds none calls [`Disk::wait_for_room`].
    pub fn begin(
        &self,
        write: bool,
        sector: u64,
        pieces: &[(u64, u32)],
    ) -> Result<Option<Ticket>, IoError> {
        let mut len = 0usize;
        for &(_, piece) in pieces {
            if !(piece as usize).is_multiple_of(SECTOR) {
                return Err(IoError::OutOfRange);
            }
            len += piece as usize;
        }
        check_range(self.sectors, sector, len)?;
        if write && self.read_only {
            return Err(IoError::ReadOnly);
        }
        self.offer(
            if write { T_OUT } else { T_IN },
            sector,
            Payload::Pieces(pieces),
        )
    }

    /// Waits until a request of [`Disk::begin`] with `pieces` pieces may
    /// find room. For a caller that holds no ticket.
    pub fn wait_for_room(&self, pieces: usize) {
        self.room.wait_until(|| {
            let state = self.state.lock();
            state.broken
                || (usize::from(state.vq.queue.free()) >= 2 + pieces && !state.free.is_empty())
        });
    }

    /// Waits for a request of [`Disk::begin`] and says how it ended.
    pub fn finish(&self, ticket: Ticket) -> Result<(), IoError> {
        self.wait(ticket)
    }

    /// The device broke the rules and is no longer used: memory it was
    /// given may still be written by it.
    pub fn is_broken(&self) -> bool {
        self.state.lock().broken
    }

    /// Reads or writes through memory of the driver's own, for callers
    /// whose buffer a device cannot be pointed at. `copy` moves a piece
    /// between that memory and the caller's buffer: its offset there and
    /// its length.
    fn copy_io(
        &self,
        write: bool,
        mut sector: u64,
        len: usize,
        mut copy: impl FnMut(&Dma, usize, usize),
    ) -> Result<(), IoError> {
        let mut done = 0;
        while done < len {
            let piece = (len - done).min(PAGE_SIZE << BOUNCE_ORDER);
            let order = piece.div_ceil(PAGE_SIZE).next_power_of_two().ilog2() as usize;
            let bounce = Dma::alloc(order).ok_or(IoError::Device)?;
            if write {
                copy(&bounce, done, piece);
            }
            let payload = Payload::Data {
                addr: bounce.phys().0,
                len: piece as u32,
            };
            let ticket = self.submit(if write { T_OUT } else { T_IN }, sector, payload)?;
            // The memory is not freed before the device is done with it:
            // `wait` returns only then, or when the device is given up on,
            // and then the memory is kept for good.
            if let Err(e) = self.wait(ticket) {
                if self.state.lock().broken {
                    core::mem::forget(bounce);
                }
                return Err(e);
            }
            if !write {
                copy(&bounce, done, piece);
            }
            done += piece;
            sector += (piece / SECTOR) as u64;
        }
        Ok(())
    }
}

impl BlockDevice for Disk {
    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn read(&self, sector: u64, buf: &mut [u8]) -> Result<(), IoError> {
        check_range(self.sectors, sector, buf.len())?;
        self.copy_io(false, sector, buf.len(), |bounce, at, len| {
            bounce.read(0, &mut buf[at..at + len])
        })
    }

    fn write(&self, sector: u64, buf: &[u8]) -> Result<(), IoError> {
        check_range(self.sectors, sector, buf.len())?;
        if self.read_only {
            return Err(IoError::ReadOnly);
        }
        self.copy_io(true, sector, buf.len(), |bounce, at, len| {
            bounce.write(0, &buf[at..at + len])
        })
    }

    fn flush(&self) -> Result<(), IoError> {
        if !self.flush {
            // A device without the feature has no cache to empty.
            return Ok(());
        }
        if !self.changed.load(Ordering::Acquire) {
            // Nothing was ever written or discarded: the cache holds nothing of this
            // machine's. A disk only read (the root of most programs)
            // was flushed at every stop, which on Spark is a full sync
            // of the host's file.
            return Ok(());
        }
        let ticket = self.submit(T_FLUSH, 0, Payload::None)?;
        self.wait(ticket)
    }

    fn discard(&self, mut sector: u64, mut sectors: u64) -> Result<(), IoError> {
        if self.discard_max == 0 {
            return Err(IoError::Unsupported);
        }
        if self.read_only {
            return Err(IoError::ReadOnly);
        }
        if sector
            .checked_add(sectors)
            .is_none_or(|end| end > self.sectors)
        {
            return Err(IoError::OutOfRange);
        }
        while sectors > 0 {
            let piece = sectors.min(u64::from(self.discard_max)) as u32;
            let ticket = self.submit(
                T_DISCARD,
                0,
                Payload::Range {
                    sector,
                    sectors: piece,
                },
            )?;
            self.wait(ticket)?;
            sector += u64::from(piece);
            sectors -= u64::from(piece);
        }
        Ok(())
    }

    fn can_discard(&self) -> bool {
        self.discard_max > 0 && !self.read_only
    }

    fn read_only(&self) -> bool {
        self.read_only
    }
}
