//! The kernel heap.
//!
//! Small objects come from per-size free lists carved out of single frames;
//! anything larger than half a page takes whole frames from the frame
//! allocator. Frames given to a size class stay with it: the kernel's small
//! objects are a few megabytes and returning them is not worth a second
//! bookkeeping structure yet.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::addr::{PAGE_SHIFT, PAGE_SIZE, PHYS_OFFSET, PhysAddr};
use crate::sync::SpinLock;
use crate::upcall;

const MIN_SHIFT: usize = 4;
const MAX_SHIFT: usize = 11;
const CLASSES: usize = MAX_SHIFT - MIN_SHIFT + 1;

struct FreeList(*mut FreeNode);

// SAFETY: the list is only reached through its spinlock.
unsafe impl Send for FreeList {}

struct FreeNode {
    next: *mut FreeNode,
}

/// The allocator behind `alloc::` in the kernel.
pub struct Heap {
    classes: [SpinLock<FreeList>; CLASSES],
    small_frames: AtomicUsize,
    large_frames: AtomicUsize,
}

/// The global allocator of the kernel.
#[global_allocator]
pub static HEAP: Heap = Heap {
    classes: [const { SpinLock::new(FreeList(ptr::null_mut())) }; CLASSES],
    small_frames: AtomicUsize::new(0),
    large_frames: AtomicUsize::new(0),
};

/// Frames the heap holds: `(in size classes, in large allocations)`.
pub fn usage() -> (usize, usize) {
    (
        HEAP.small_frames.load(Ordering::Relaxed),
        HEAP.large_frames.load(Ordering::Relaxed),
    )
}

fn class_of(layout: Layout) -> Option<usize> {
    let size = layout.size().max(layout.align()).max(1 << MIN_SHIFT);
    let shift = size.next_power_of_two().trailing_zeros() as usize;
    (shift <= MAX_SHIFT).then(|| shift - MIN_SHIFT)
}

fn order_of(layout: Layout) -> usize {
    let size = layout.size().max(layout.align());
    (size.next_power_of_two() >> PAGE_SHIFT).trailing_zeros() as usize
}

// SAFETY: every block handed out is exclusive (popped from a locked list or
// a fresh frame range), aligned to its power-of-two size class or frame
// order, which covers `layout.align()`, and at least `layout.size()` long.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let Some(class) = class_of(layout) else {
            let order = order_of(layout);
            return match upcall::jk_frame_alloc(order) {
                Some(pa) => {
                    self.large_frames.fetch_add(1 << order, Ordering::Relaxed);
                    pa.as_ptr()
                }
                None => ptr::null_mut(),
            };
        };
        let mut list = self.classes[class].lock();
        if list.0.is_null() {
            let Some(pa) = upcall::jk_frame_alloc(0) else {
                return ptr::null_mut();
            };
            self.small_frames.fetch_add(1, Ordering::Relaxed);
            let size = 1usize << (class + MIN_SHIFT);
            let base = pa.as_ptr::<u8>();
            for off in (0..PAGE_SIZE).step_by(size) {
                // SAFETY: `off` stays inside the frame just allocated, and
                // each block is at least 16 bytes and 16-aligned.
                unsafe {
                    let node = base.add(off).cast::<FreeNode>();
                    node.write(FreeNode { next: list.0 });
                    list.0 = node;
                }
            }
        }
        let node = list.0;
        // SAFETY: `node` is non-null and points at a free block of this class.
        list.0 = unsafe { (*node).next };
        node.cast()
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let Some(class) = class_of(layout) else {
            let order = order_of(layout);
            self.large_frames.fetch_sub(1 << order, Ordering::Relaxed);
            upcall::jk_frame_free(PhysAddr((ptr as usize - PHYS_OFFSET) as u64), order);
            return;
        };
        let mut list = self.classes[class].lock();
        let node = ptr.cast::<FreeNode>();
        // SAFETY: the caller returns a block of this class that nothing else
        // references any more.
        unsafe { node.write(FreeNode { next: list.0 }) };
        list.0 = node;
    }
}
