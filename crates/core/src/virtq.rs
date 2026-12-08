//! The split virtqueue: how a driver and a virtio device exchange buffers.
//!
//! The memory of a queue is shared with the device, so this code reaches it
//! through [`Mem`] and treats every value it reads as input: a device that
//! misbehaves gets [`Broken`], never an out-of-bounds index. What the
//! driver itself needs to remember (which descriptors are free, which chain
//! each request owns) is kept outside the shared memory for the same
//! reason.
//!
//! Layout and rules: Virtual I/O Device (VIRTIO) 1.2, section 2.7.

use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};

/// The largest queue the machine contract allows.
pub const MAX_SIZE: u16 = 256;

const DESC_SIZE: usize = 16;
const F_NEXT: u16 = 1;
const F_WRITE: u16 = 2;
/// `used.flags`: the device does not need to be told about new buffers.
const USED_NO_NOTIFY: u16 = 1;

/// The memory of a queue. Offsets are in bytes from its start; values are
/// little-endian. Implementations bound-check: an offset outside the
/// region is a bug of this module and may panic.
pub trait Mem {
    fn read_u16(&self, off: usize) -> u16;
    fn read_u32(&self, off: usize) -> u32;
    fn write_u16(&self, off: usize, value: u16);
    fn write_u32(&self, off: usize, value: u32);
    fn write_u64(&self, off: usize, value: u64);
}

/// Where the three parts of a queue of `size` entries go in one region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// The descriptor table is at offset 0.
    pub avail: usize,
    pub used: usize,
    /// Bytes the region needs.
    pub bytes: usize,
}

impl Layout {
    pub const fn new(size: u16) -> Layout {
        let n = size as usize;
        let avail = n * DESC_SIZE;
        // flags, idx, ring, used_event; the used ring is aligned to 4.
        let used = (avail + 4 + 2 * n + 2 + 3) & !3;
        // flags, idx, ring of (id, len), avail_event.
        Layout {
            avail,
            used,
            bytes: used + 4 + 8 * n + 2,
        }
    }
}

/// One buffer of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seg {
    /// Guest-physical address.
    pub addr: u64,
    pub len: u32,
    /// Whether the device writes it (otherwise it only reads it).
    pub write: bool,
}

/// The queue cannot take the request now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddError {
    /// Not enough free descriptors: try again after a completion.
    Full,
    /// No buffers, more than the queue has, or one the device reads after
    /// one it writes.
    Invalid,
}

/// The device wrote something to the queue that no correct device writes.
/// The queue must not be used again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Broken;

/// The driver's side of a queue.
pub struct Queue<M> {
    mem: M,
    size: u16,
    layout: Layout,
    event_idx: bool,
    /// The driver's own copy of each descriptor's link: the free list and
    /// the chains in flight.
    next: Vec<u16>,
    /// Descriptors in the chain that starts at each index; 0 when no chain
    /// in flight starts there.
    chain: Vec<u16>,
    free_head: u16,
    free: u16,
    /// Next index of the available ring, not wrapped.
    avail_idx: u16,
    /// `avail_idx` when the device was last told.
    notified: u16,
    /// Next entry of the used ring to look at, not wrapped.
    last_used: u16,
}

impl<M: Mem> Queue<M> {
    /// A queue of `size` entries (a power of two up to [`MAX_SIZE`]) over
    /// zeroed memory of at least `Layout::new(size).bytes`.
    pub fn new(mem: M, size: u16, event_idx: bool) -> Queue<M> {
        assert!(
            size.is_power_of_two() && size <= MAX_SIZE,
            "bad virtqueue size {size}"
        );
        Queue {
            mem,
            size,
            layout: Layout::new(size),
            event_idx,
            next: (1..=size).collect(),
            chain: vec![0; size as usize],
            free_head: 0,
            free: size,
            avail_idx: 0,
            notified: 0,
            last_used: 0,
        }
    }

    pub fn size(&self) -> u16 {
        self.size
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    pub fn mem(&self) -> &M {
        &self.mem
    }

    /// Free descriptors: the longest request [`Queue::add`] takes now.
    pub fn free(&self) -> u16 {
        self.free
    }

    /// Requests the device has not returned.
    pub fn in_flight(&self) -> bool {
        self.free != self.size
    }

    /// The head [`Queue::add`] will give its next request, for a driver
    /// that keeps per-request memory indexed by head.
    pub fn next_head(&self) -> u16 {
        self.free_head
    }

    /// Hands a request to the device: the buffers it reads, then the ones
    /// it writes. Returns the head that names the request when it comes
    /// back. The device is not told: see [`Queue::needs_notify`].
    pub fn add(&mut self, segs: &[Seg]) -> Result<u16, AddError> {
        let count = segs.len();
        if count == 0
            || count > self.size as usize
            || segs.windows(2).any(|w| w[0].write && !w[1].write)
        {
            return Err(AddError::Invalid);
        }
        if count > self.free as usize {
            return Err(AddError::Full);
        }
        let head = self.free_head;
        let mut at = head;
        for (i, seg) in segs.iter().enumerate() {
            let last = i + 1 == count;
            let off = at as usize * DESC_SIZE;
            let link = self.next[at as usize];
            let flags = if seg.write { F_WRITE } else { 0 } | if last { 0 } else { F_NEXT };
            self.mem.write_u64(off, seg.addr);
            self.mem.write_u32(off + 8, seg.len);
            self.mem.write_u16(off + 12, flags);
            self.mem.write_u16(off + 14, if last { 0 } else { link });
            if last {
                self.free_head = link;
            }
            at = link;
        }
        self.free -= count as u16;
        self.chain[head as usize] = count as u16;

        let slot = (self.avail_idx & (self.size - 1)) as usize;
        self.mem.write_u16(self.layout.avail + 4 + 2 * slot, head);
        // The device must see the entry before the index that covers it.
        fence(Ordering::SeqCst);
        self.avail_idx = self.avail_idx.wrapping_add(1);
        self.mem.write_u16(self.layout.avail + 2, self.avail_idx);
        Ok(head)
    }

    /// Whether the device must be told about the requests added since the
    /// last call. Call it after one or several [`Queue::add`].
    pub fn needs_notify(&mut self) -> bool {
        // The index must be visible before the device's wish is read, or
        // both sides could decide the other one is awake.
        fence(Ordering::SeqCst);
        let new = self.avail_idx;
        let old = core::mem::replace(&mut self.notified, new);
        if new == old {
            return false;
        }
        if self.event_idx {
            // The device asks to be told when the index passes this value.
            let event = self
                .mem
                .read_u16(self.layout.used + 4 + 8 * self.size as usize);
            new.wrapping_sub(event).wrapping_sub(1) < new.wrapping_sub(old)
        } else {
            self.mem.read_u16(self.layout.used) & USED_NO_NOTIFY == 0
        }
    }

    /// Takes a request the device has finished: its head and the number of
    /// bytes the device wrote into it.
    pub fn pop(&mut self) -> Result<Option<(u16, u32)>, Broken> {
        let used_idx = self.mem.read_u16(self.layout.used + 2);
        let pending = used_idx.wrapping_sub(self.last_used);
        if pending == 0 {
            return Ok(None);
        }
        // The entry, and the buffers it names, were written before the
        // index: without the barrier a weakly ordered CPU (ARM64) may read
        // them first, see an entry of the previous lap, and take the
        // device for broken.
        fence(Ordering::Acquire);
        // No device returns more requests than it was given.
        if pending > self.size - self.free {
            return Err(Broken);
        }
        let slot = (self.last_used & (self.size - 1)) as usize;
        let id = self.mem.read_u32(self.layout.used + 4 + 8 * slot);
        let len = self.mem.read_u32(self.layout.used + 8 + 8 * slot);
        if id >= u32::from(self.size) || self.chain[id as usize] == 0 {
            return Err(Broken);
        }
        let head = id as u16;
        let count = core::mem::take(&mut self.chain[head as usize]);
        // Put the chain back on the free list, following the driver's own
        // links.
        let mut tail = head;
        for _ in 1..count {
            tail = self.next[tail as usize];
        }
        self.next[tail as usize] = self.free_head;
        self.free_head = head;
        self.free += count;
        self.last_used = self.last_used.wrapping_add(1);
        Ok(Some((head, len)))
    }

    /// Asks for an interrupt at the next request the device finishes.
    /// Returns whether one finished meanwhile: the caller then calls
    /// [`Queue::pop`] again instead of waiting.
    pub fn arm(&mut self) -> bool {
        if self.event_idx {
            self.mem.write_u16(
                self.layout.avail + 4 + 2 * self.size as usize,
                self.last_used,
            );
        }
        fence(Ordering::SeqCst);
        self.mem.read_u16(self.layout.used + 2) != self.last_used
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::RefCell;

    /// Queue memory on the host.
    struct Bytes(RefCell<Vec<u8>>);

    impl Bytes {
        fn new(size: u16) -> Bytes {
            Bytes(RefCell::new(vec![0; Layout::new(size).bytes]))
        }
    }

    impl Mem for &Bytes {
        fn read_u16(&self, off: usize) -> u16 {
            u16::from_le_bytes(self.0.borrow()[off..off + 2].try_into().unwrap())
        }
        fn read_u32(&self, off: usize) -> u32 {
            u32::from_le_bytes(self.0.borrow()[off..off + 4].try_into().unwrap())
        }
        fn write_u16(&self, off: usize, value: u16) {
            self.0.borrow_mut()[off..off + 2].copy_from_slice(&value.to_le_bytes());
        }
        fn write_u32(&self, off: usize, value: u32) {
            self.0.borrow_mut()[off..off + 4].copy_from_slice(&value.to_le_bytes());
        }
        fn write_u64(&self, off: usize, value: u64) {
            self.0.borrow_mut()[off..off + 8].copy_from_slice(&value.to_le_bytes());
        }
    }

    /// The device's side, written from the specification rather than from
    /// the driver above.
    struct Device<'a> {
        mem: &'a Bytes,
        size: u16,
        layout: Layout,
        seen: u16,
        used: u16,
    }

    impl<'a> Device<'a> {
        fn new(mem: &'a Bytes, size: u16) -> Self {
            Device {
                mem,
                size,
                layout: Layout::new(size),
                seen: 0,
                used: 0,
            }
        }

        /// Takes the next available request: its head and its buffers.
        fn take(&mut self) -> Option<(u16, Vec<Seg>)> {
            let mem = self.mem;
            if mem.read_u16(self.layout.avail + 2) == self.seen {
                return None;
            }
            let slot = (self.seen % self.size) as usize;
            let head = mem.read_u16(self.layout.avail + 4 + 2 * slot);
            self.seen = self.seen.wrapping_add(1);
            let mut segs = Vec::new();
            let mut at = head;
            loop {
                assert!(
                    at < self.size && segs.len() < self.size as usize,
                    "bad chain"
                );
                let off = at as usize * DESC_SIZE;
                let addr = u64::from(mem.read_u32(off)) | u64::from(mem.read_u32(off + 4)) << 32;
                let flags = mem.read_u16(off + 12);
                segs.push(Seg {
                    addr,
                    len: mem.read_u32(off + 8),
                    write: flags & F_WRITE != 0,
                });
                if flags & F_NEXT == 0 {
                    break;
                }
                at = mem.read_u16(off + 14);
            }
            Some((head, segs))
        }

        fn finish(&mut self, id: u32, len: u32) {
            let mem = self.mem;
            let slot = (self.used % self.size) as usize;
            mem.write_u32(self.layout.used + 4 + 8 * slot, id);
            mem.write_u32(self.layout.used + 8 + 8 * slot, len);
            self.used = self.used.wrapping_add(1);
            mem.write_u16(self.layout.used + 2, self.used);
        }

        /// Asks to be told when the available index passes `at`.
        fn want_notify_after(&self, at: u16) {
            self.mem
                .write_u16(self.layout.used + 4 + 8 * self.size as usize, at);
        }

        fn used_event(&self) -> u16 {
            self.mem
                .read_u16(self.layout.avail + 4 + 2 * self.size as usize)
        }
    }

    fn seg(addr: u64, write: bool) -> Seg {
        Seg {
            addr,
            len: 512,
            write,
        }
    }

    #[test]
    fn the_layout_matches_the_specification() {
        // 256 entries: 4096 bytes of descriptors, 518 of available ring,
        // padding to a multiple of 4, 2054 of used ring.
        assert_eq!(
            Layout::new(256),
            Layout {
                avail: 4096,
                used: 4616,
                bytes: 6670
            }
        );
        assert_eq!(
            Layout::new(8),
            Layout {
                avail: 128,
                used: 152,
                bytes: 222
            }
        );
    }

    #[test]
    fn a_request_reaches_the_device_and_comes_back() {
        let mem = Bytes::new(8);
        let mut q = Queue::new(&mem, 8, true);
        let mut dev = Device::new(&mem, 8);
        let sent = [seg(0x1000, false), seg(0x2000, true), seg(0x3000, true)];
        let head = q.add(&sent).unwrap();
        assert_eq!(q.free(), 5);
        let (got_head, got) = dev.take().unwrap();
        assert_eq!((got_head, &got[..]), (head, &sent[..]));
        assert_eq!(q.pop(), Ok(None));
        dev.finish(u32::from(head), 1024);
        assert_eq!(q.pop(), Ok(Some((head, 1024))));
        assert_eq!(q.pop(), Ok(None));
        assert_eq!(q.free(), 8);
        assert!(!q.in_flight());
    }

    #[test]
    fn a_full_queue_refuses_and_recovers() {
        let mem = Bytes::new(4);
        let mut q = Queue::new(&mem, 4, false);
        let mut dev = Device::new(&mem, 4);
        let a = q.add(&[seg(1, false), seg(2, true)]).unwrap();
        let b = q.add(&[seg(3, false)]).unwrap();
        assert_eq!(q.add(&[seg(4, false), seg(5, true)]), Err(AddError::Full));
        assert_eq!(q.add(&[]), Err(AddError::Invalid));
        assert_eq!(
            q.add(&[seg(1, true), seg(2, false)]),
            Err(AddError::Invalid)
        );
        assert_eq!(q.add(&[seg(1, false); 5]), Err(AddError::Invalid));
        // Completions out of order.
        dev.take().unwrap();
        dev.take().unwrap();
        dev.finish(u32::from(b), 0);
        dev.finish(u32::from(a), 1);
        assert_eq!(q.pop(), Ok(Some((b, 0))));
        assert_eq!(q.pop(), Ok(Some((a, 1))));
        // Every descriptor is usable again, in one chain.
        q.add(&[seg(1, false), seg(2, false), seg(3, true), seg(4, true)])
            .unwrap();
        let (_, segs) = dev.take().unwrap();
        assert_eq!(segs.len(), 4);
    }

    #[test]
    #[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
    fn many_rounds_keep_every_descriptor() {
        // Chains of changing length, completed in a different order than
        // sent, across the wrap of the 16-bit indices.
        let mem = Bytes::new(16);
        let mut q = Queue::new(&mem, 16, true);
        let mut dev = Device::new(&mem, 16);
        let mut state = 0x9e37_79b9u32;
        let mut rand = move |n: u32| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state % n
        };
        let mut flying: Vec<(u16, Vec<Seg>)> = Vec::new();
        for round in 0..70_000u64 {
            let count = 1 + rand(5) as usize;
            let segs: Vec<Seg> = (0..count)
                .map(|i| Seg {
                    addr: round << 8 | i as u64,
                    len: rand(4096),
                    write: i * 2 >= count,
                })
                .collect();
            match q.add(&segs) {
                Ok(head) => {
                    let (seen_head, seen) = dev.take().expect("the device sees the request");
                    assert_eq!((seen_head, &seen), (head, &segs));
                    assert!(
                        flying.iter().all(|(h, _)| *h != head),
                        "head {head} given twice"
                    );
                    flying.push((head, segs));
                }
                Err(AddError::Full) => assert!(!flying.is_empty()),
                Err(e) => panic!("{e:?}"),
            }
            while flying.len() > rand(4) as usize {
                let (head, segs) = flying.swap_remove(rand(flying.len() as u32) as usize);
                dev.finish(u32::from(head), segs.len() as u32);
                assert_eq!(q.pop(), Ok(Some((head, segs.len() as u32))));
            }
            let used: usize = flying.iter().map(|(_, s)| s.len()).sum();
            assert_eq!(q.free() as usize, 16 - used);
        }
    }

    #[test]
    fn the_device_is_told_only_when_it_asks() {
        let mem = Bytes::new(8);
        let mut q = Queue::new(&mem, 8, true);
        let dev = Device::new(&mem, 8);
        // The device waits for the first request (event 0).
        q.add(&[seg(1, false)]).unwrap();
        assert!(q.needs_notify());
        assert!(!q.needs_notify(), "nothing new since the last call");
        // It is busy and wants to hear only when index 3 is passed.
        dev.want_notify_after(3);
        q.add(&[seg(2, false)]).unwrap();
        assert!(!q.needs_notify());
        q.add(&[seg(3, false)]).unwrap();
        q.add(&[seg(4, false)]).unwrap();
        assert!(q.needs_notify(), "a batch that passes the event index");
        q.add(&[seg(5, false)]).unwrap();
        assert!(!q.needs_notify());
    }

    #[test]
    fn without_event_index_the_flag_decides() {
        let mem = Bytes::new(8);
        let mut q = Queue::new(&mem, 8, false);
        q.add(&[seg(1, false)]).unwrap();
        assert!(q.needs_notify());
        (&mem).write_u16(Layout::new(8).used, USED_NO_NOTIFY);
        q.add(&[seg(2, false)]).unwrap();
        assert!(!q.needs_notify());
    }

    #[test]
    fn arming_closes_the_race_with_a_completion() {
        let mem = Bytes::new(8);
        let mut q = Queue::new(&mem, 8, true);
        let mut dev = Device::new(&mem, 8);
        let a = q.add(&[seg(1, false)]).unwrap();
        let b = q.add(&[seg(2, false)]).unwrap();
        dev.take().unwrap();
        dev.take().unwrap();
        dev.finish(u32::from(a), 0);
        assert_eq!(q.pop(), Ok(Some((a, 0))));
        assert_eq!(q.pop(), Ok(None));
        // The second request finishes between the last look and the arm.
        dev.finish(u32::from(b), 0);
        assert!(q.arm(), "the completion is noticed without an interrupt");
        assert_eq!(dev.used_event(), 1);
        assert_eq!(q.pop(), Ok(Some((b, 0))));
        assert!(!q.arm());
        assert_eq!(dev.used_event(), 2);
    }

    #[test]
    fn a_device_that_lies_breaks_the_queue_and_nothing_else() {
        let layout = Layout::new(8);
        // A head that was never given.
        let mem = Bytes::new(8);
        let mut q = Queue::new(&mem, 8, true);
        let head = q.add(&[seg(1, false), seg(2, true)]).unwrap();
        (&mem).write_u32(layout.used + 4, u32::from(head) + 1);
        (&mem).write_u16(layout.used + 2, 1);
        assert_eq!(q.pop(), Err(Broken));

        // A head outside the queue.
        let mem = Bytes::new(8);
        let mut q = Queue::new(&mem, 8, true);
        q.add(&[seg(1, false)]).unwrap();
        (&mem).write_u32(layout.used + 4, 0xffff_ffff);
        (&mem).write_u16(layout.used + 2, 1);
        assert_eq!(q.pop(), Err(Broken));

        // More completions than requests.
        let mem = Bytes::new(8);
        let mut q = Queue::new(&mem, 8, true);
        q.add(&[seg(1, false)]).unwrap();
        (&mem).write_u16(layout.used + 2, 2);
        assert_eq!(q.pop(), Err(Broken));

        // The same request twice.
        let mem = Bytes::new(8);
        let mut q = Queue::new(&mem, 8, true);
        let a = q.add(&[seg(1, false)]).unwrap();
        q.add(&[seg(2, false)]).unwrap();
        (&mem).write_u32(layout.used + 4, u32::from(a));
        (&mem).write_u32(layout.used + 12, u32::from(a));
        (&mem).write_u16(layout.used + 2, 2);
        assert_eq!(q.pop(), Ok(Some((a, 0))));
        assert_eq!(q.pop(), Err(Broken));

        // Descriptors the device scribbled over do not change what the
        // driver frees.
        let mem = Bytes::new(8);
        let mut q = Queue::new(&mem, 8, true);
        let a = q.add(&[seg(1, false), seg(2, true)]).unwrap();
        mem.0.borrow_mut()[..layout.avail].fill(0xff);
        (&mem).write_u32(layout.used + 4, u32::from(a));
        (&mem).write_u16(layout.used + 2, 1);
        assert_eq!(q.pop(), Ok(Some((a, 0))));
        assert_eq!(q.free(), 8);
    }
}
