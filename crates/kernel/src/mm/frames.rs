//! The physical frame allocator and the per-frame reference counts.
//!
//! Every frame of RAM has a reference count from the first day: a frame
//! mapped by two address spaces, or held by the page cache and a mapping, is
//! freed when the last holder lets go. This module is safe code, but the
//! hardware layer trusts it: a frame handed out twice would be a memory
//! safety bug the compiler cannot see.

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use jk_core::buddy::{Buddy, MAX_ORDER, Meta};
use jk_hal::addr::{PAGE_SIZE, PhysAddr};
use jk_hal::boot::{self, BootInfo};
use jk_hal::sync::{Once, SpinLock};

struct FrameTable {
    /// Frame number of the first entry of the tables.
    base: usize,
    refs: &'static [AtomicU32],
    buddy: SpinLock<Buddy<&'static mut [Meta]>>,
    total: usize,
}

static TABLE: Once<FrameTable> = Once::new();
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

fn table() -> &'static FrameTable {
    TABLE.get().expect("frame allocator used before init")
}

/// Takes over the free RAM. Called once by the boot CPU.
pub fn init(boot: &BootInfo) {
    let ram = boot.ram.as_slice();
    let first = ram.iter().map(|r| r.start).min().expect("no RAM") as usize / PAGE_SIZE;
    let last = ram.iter().map(|r| r.end).max().expect("no RAM") as usize / PAGE_SIZE;
    // Buddies are found by index arithmetic, so the table starts on a
    // boundary of the largest block.
    let base = first & !((1 << MAX_ORDER) - 1);
    let frames = last - base;
    let refs =
        boot::early_slice(frames, |_| AtomicU32::new(0)).expect("no memory for the frame table");
    let meta =
        boot::early_slice(frames, |_| Meta::RESERVED).expect("no memory for the frame table");
    let free = boot::take_free_memory().expect("free memory already taken");
    let mut buddy = Buddy::new(meta);
    for r in free.as_slice() {
        buddy
            .add_range(
                r.start as usize / PAGE_SIZE - base,
                r.end as usize / PAGE_SIZE - base,
            )
            .expect("free memory regions overlap");
    }
    let total = buddy.free_frames();
    TABLE.call_once(|| FrameTable {
        base,
        refs,
        buddy: SpinLock::new(buddy),
        total,
    });
}

/// Allocates `2^order` contiguous frames, zeroed.
pub fn alloc(order: usize) -> Option<PhysAddr> {
    let pa = alloc_stale(order)?;
    for i in 0..1usize << order {
        jk_hal::frame::zero(PhysAddr(pa.0 + (i * PAGE_SIZE) as u64));
    }
    Some(pa)
}

/// Allocates `2^order` contiguous frames that hold whatever their last
/// owner left in them.
fn alloc_stale(order: usize) -> Option<PhysAddr> {
    let t = table();
    let idx = t.buddy.lock().alloc(order)?;
    ALLOCATED.fetch_add(1 << order, Ordering::Relaxed);
    Some(PhysAddr::from_pfn(t.base + idx))
}

/// Frees frames from [`alloc`]. Panics on a double free or a wrong order:
/// continuing would hand the same memory to two owners.
pub fn free(pa: PhysAddr, order: usize) {
    let t = table();
    if let Err(e) = t.buddy.lock().free(pa.pfn() - t.base, order) {
        panic!("bad frame free of {:#x} order {order}: {e:?}", pa.0);
    }
    ALLOCATED.fetch_sub(1 << order, Ordering::Relaxed);
}

/// `(frames the allocator manages, frames in use)`.
pub fn usage() -> (usize, usize) {
    (table().total, ALLOCATED.load(Ordering::Relaxed))
}

/// A free block for the host to take back: `(address, order)`, the
/// largest the host was not told of, of `min_order` or more. Nobody is
/// handed it until [`put_reported`] gives it back. `None` when there is
/// none, or when taking one would leave less free memory than the kernel
/// keeps for itself twice over: reporting must never be why an
/// allocation fails.
pub fn take_unreported(min_order: usize) -> Option<(PhysAddr, usize)> {
    let t = table();
    let mut buddy = t.buddy.lock();
    let largest = (min_order..=MAX_ORDER)
        .rev()
        .find(|&o| buddy.unreported_blocks(o) > 0)?;
    let free = buddy.free_frames();
    if free < (1 << largest) + 2 * reserve(t.total) {
        return None;
    }
    let (idx, order) = buddy.take_unreported(min_order)?;
    ALLOCATED.fetch_add(1 << order, Ordering::Relaxed);
    Some((PhysAddr::from_pfn(t.base + idx), order))
}

/// Gives back a block from [`take_unreported`] the host was told of.
pub fn put_reported(pa: PhysAddr, order: usize) {
    let t = table();
    if let Err(e) = t.buddy.lock().put_reported(pa.pfn() - t.base, order) {
        panic!(
            "bad return of reported frames {:#x} order {order}: {e:?}",
            pa.0
        );
    }
    ALLOCATED.fetch_sub(1 << order, Ordering::Relaxed);
}

/// Gives back a block from [`take_unreported`] the host was not told of.
pub fn put_unreported(pa: PhysAddr, order: usize) {
    free(pa, order);
}

/// Free blocks of `min_order` or larger the host was not told of.
pub fn unreported_blocks(min_order: usize) -> usize {
    table().buddy.lock().unreported_blocks(min_order)
}

/// The frames no page of a program or of the page cache may take.
fn reserve(total: usize) -> usize {
    (total / 64).clamp(64, 1024)
}

/// References held on the frame at `pa`.
pub fn refs(pa: PhysAddr) -> u32 {
    let t = table();
    t.refs[pa.pfn() - t.base].load(Ordering::Acquire)
}

/// One reference to a single frame. The frame is freed when the last
/// reference is dropped.
pub struct Frame(PhysAddr);

impl Frame {
    /// A new zeroed frame with one reference: a page of a program or of
    /// the page cache. `None` when memory is down to what is kept for
    /// the kernel itself, which needs some to give memory back: lists
    /// of pages to evict, requests to the disk.
    pub fn alloc() -> Option<Frame> {
        let frame = Frame::alloc_stale()?;
        jk_hal::frame::zero(frame.0);
        Some(frame)
    }

    /// As [`Frame::alloc`], but the frame holds what its last owner left
    /// in it: for a page that is about to be written from end to end,
    /// by the disk or from the application's memory, where zeros would
    /// be written only to be written over. Whoever asks answers for
    /// nobody seeing the page before that, and for what is done with it
    /// if the data does not all come.
    pub fn alloc_stale() -> Option<Frame> {
        let (total, used) = usage();
        if total - used <= reserve(total) {
            return None;
        }
        let pa = alloc_stale(0)?;
        let t = table();
        t.refs[pa.pfn() - t.base].store(1, Ordering::Release);
        Some(Frame(pa))
    }

    /// The frame's address.
    pub fn addr(&self) -> PhysAddr {
        self.0
    }

    /// References to the frame, this one included.
    pub fn refs(&self) -> u32 {
        let t = table();
        t.refs[self.0.pfn() - t.base].load(Ordering::Acquire)
    }

    /// Gives up the handle without dropping the reference: the reference now
    /// belongs to whatever records the address (a page table entry).
    pub fn into_raw(self) -> PhysAddr {
        let pa = self.0;
        core::mem::forget(self);
        pa
    }

    /// A new reference to a frame that somebody else holds a reference to
    /// and keeps for as long as this call takes.
    pub fn share(pa: PhysAddr) -> Frame {
        let t = table();
        t.refs[pa.pfn() - t.base].fetch_add(1, Ordering::AcqRel);
        Frame(pa)
    }

    /// Takes back a reference given away with [`Frame::into_raw`].
    pub fn from_raw(pa: PhysAddr) -> Frame {
        Frame(pa)
    }
}

impl Clone for Frame {
    fn clone(&self) -> Frame {
        let t = table();
        t.refs[self.0.pfn() - t.base].fetch_add(1, Ordering::AcqRel);
        Frame(self.0)
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        let t = table();
        if t.refs[self.0.pfn() - t.base].fetch_sub(1, Ordering::AcqRel) == 1 {
            free(self.0, 0);
        }
    }
}
