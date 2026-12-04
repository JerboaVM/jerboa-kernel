//! Buddy allocator over page frame indices.
//!
//! The allocator owns no memory: it tracks which frames of an index range are
//! free in a table of [`Meta`] the caller provides (a static array in the
//! kernel, a `Vec` in the tests). Free blocks of each order are doubly linked
//! through that table, so allocation and release are O(orders) with no heap.

/// Largest block is `2^MAX_ORDER` frames: 4 MiB of 4 KiB frames, enough to
/// report free memory to the host in 2 MiB units.
pub const MAX_ORDER: usize = 10;
const ORDERS: usize = MAX_ORDER + 1;
const NIL: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    /// Not managed: a hole, firmware data, or memory not handed over yet.
    Reserved,
    /// First frame of a free block of `order`.
    Free,
    /// First frame of an allocated block of `order`.
    Allocated,
    /// Any frame of a block other than its first.
    Tail,
}

/// Per-frame bookkeeping of the allocator.
#[derive(Clone, Copy, Debug)]
pub struct Meta {
    next: u32,
    prev: u32,
    order: u8,
    state: State,
}

impl Meta {
    /// The state every frame starts in: not managed.
    pub const RESERVED: Meta = Meta {
        next: NIL,
        prev: NIL,
        order: 0,
        state: State::Reserved,
    };
}

/// Misuse of the allocator that it detects instead of corrupting itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuddyError {
    /// The frame is not the first frame of an allocated block.
    NotAllocated,
    /// The block was allocated with a different order.
    WrongOrder,
    /// Part of the range is outside the table or already managed.
    BadRange,
}

/// The allocator. `S` is the table: `&mut [Meta]`, `Vec<Meta>`, ...
pub struct Buddy<S> {
    meta: S,
    heads: [u32; ORDERS],
    free: [usize; ORDERS],
}

impl<S: AsRef<[Meta]> + AsMut<[Meta]>> Buddy<S> {
    /// Wraps a table. Every entry must be [`Meta::RESERVED`]; frames become
    /// allocatable through [`Buddy::add_range`].
    pub fn new(meta: S) -> Self {
        debug_assert!(meta.as_ref().iter().all(|m| m.state == State::Reserved));
        assert!(meta.as_ref().len() < NIL as usize);
        Self {
            meta,
            heads: [NIL; ORDERS],
            free: [0; ORDERS],
        }
    }

    /// Frames the table covers.
    pub fn len(&self) -> usize {
        self.meta.as_ref().len()
    }

    /// Whether the table covers no frame at all.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Free frames, in frames.
    pub fn free_frames(&self) -> usize {
        self.free
            .iter()
            .enumerate()
            .map(|(order, n)| n << order)
            .sum()
    }

    /// Free blocks of each order, smallest first.
    pub fn free_blocks(&self) -> [usize; ORDERS] {
        self.free
    }

    /// Hands the reserved frames `start..end` to the allocator.
    pub fn add_range(&mut self, start: usize, end: usize) -> Result<(), BuddyError> {
        let meta = self.meta.as_mut();
        if start > end
            || end > meta.len()
            || meta[start..end].iter().any(|m| m.state != State::Reserved)
        {
            return Err(BuddyError::BadRange);
        }
        let mut at = start;
        while at < end {
            // The largest block that is aligned at `at` and fits before `end`.
            let align = if at == 0 {
                MAX_ORDER
            } else {
                (at.trailing_zeros() as usize).min(MAX_ORDER)
            };
            let fit = (end - at).ilog2() as usize;
            let order = align.min(fit);
            for m in &mut self.meta.as_mut()[at..at + (1 << order)] {
                m.state = State::Tail;
            }
            self.insert_merging(at, order);
            at += 1 << order;
        }
        Ok(())
    }

    /// Allocates `2^order` contiguous frames and returns the index of the first.
    pub fn alloc(&mut self, order: usize) -> Option<usize> {
        let from = (order..ORDERS).find(|&o| self.heads[o] != NIL)?;
        let idx = self.heads[from] as usize;
        self.unlink(idx, from);
        // Split down, giving the upper halves back.
        for o in (order..from).rev() {
            self.link(idx + (1 << o), o);
        }
        let m = &mut self.meta.as_mut()[idx];
        m.state = State::Allocated;
        m.order = order as u8;
        Some(idx)
    }

    /// Releases a block returned by [`Buddy::alloc`] with the same `order`.
    pub fn free(&mut self, idx: usize, order: usize) -> Result<(), BuddyError> {
        let m = self
            .meta
            .as_ref()
            .get(idx)
            .ok_or(BuddyError::NotAllocated)?;
        if m.state != State::Allocated {
            return Err(BuddyError::NotAllocated);
        }
        if m.order as usize != order {
            return Err(BuddyError::WrongOrder);
        }
        self.insert_merging(idx, order);
        Ok(())
    }

    /// Frees the block at `idx`, merging it with its buddy while that is free.
    fn insert_merging(&mut self, mut idx: usize, mut order: usize) {
        while order < MAX_ORDER {
            let buddy = idx ^ (1 << order);
            let Some(b) = self.meta.as_ref().get(buddy) else {
                break;
            };
            if b.state != State::Free || b.order as usize != order {
                break;
            }
            self.unlink(buddy, order);
            let (low, high) = (idx.min(buddy), idx.max(buddy));
            self.meta.as_mut()[high].state = State::Tail;
            idx = low;
            order += 1;
        }
        self.link(idx, order);
    }

    fn link(&mut self, idx: usize, order: usize) {
        let head = self.heads[order];
        let meta = self.meta.as_mut();
        meta[idx] = Meta {
            next: head,
            prev: NIL,
            order: order as u8,
            state: State::Free,
        };
        if head != NIL {
            meta[head as usize].prev = idx as u32;
        }
        self.heads[order] = idx as u32;
        self.free[order] += 1;
    }

    fn unlink(&mut self, idx: usize, order: usize) {
        let meta = self.meta.as_mut();
        let Meta { next, prev, .. } = meta[idx];
        if prev == NIL {
            self.heads[order] = next;
        } else {
            meta[prev as usize].next = next;
        }
        if next != NIL {
            meta[next as usize].prev = prev;
        }
        meta[idx].state = State::Tail;
        self.free[order] -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    fn new(frames: usize) -> Buddy<Vec<Meta>> {
        Buddy::new(vec![Meta::RESERVED; frames])
    }

    #[test]
    fn splits_and_merges_back_to_one_block() {
        let mut b = new(1 << MAX_ORDER);
        b.add_range(0, 1 << MAX_ORDER).unwrap();
        assert_eq!(b.free_blocks()[MAX_ORDER], 1);
        let a = b.alloc(0).unwrap();
        let c = b.alloc(3).unwrap();
        assert_eq!(b.free_frames(), (1 << MAX_ORDER) - 9);
        b.free(a, 0).unwrap();
        b.free(c, 3).unwrap();
        assert_eq!(b.free_blocks()[MAX_ORDER], 1);
        assert_eq!(b.free_frames(), 1 << MAX_ORDER);
    }

    #[test]
    fn respects_holes_and_unaligned_ranges() {
        let mut b = new(5000);
        b.add_range(3, 1000).unwrap();
        b.add_range(1500, 4999).unwrap();
        assert_eq!(b.free_frames(), 997 + 3499);
        let mut got = Vec::new();
        while let Some(i) = b.alloc(0) {
            assert!(
                (3..1000).contains(&i) || (1500..4999).contains(&i),
                "frame {i} is in a hole"
            );
            got.push(i);
        }
        assert_eq!(got.len(), 997 + 3499);
        got.sort_unstable();
        got.dedup();
        assert_eq!(got.len(), 997 + 3499, "a frame was handed out twice");
        assert_eq!(b.add_range(900, 1100), Err(BuddyError::BadRange));
        assert_eq!(b.add_range(4999, 5001), Err(BuddyError::BadRange));
    }

    #[test]
    fn detects_misuse() {
        let mut b = new(64);
        b.add_range(0, 64).unwrap();
        let a = b.alloc(2).unwrap();
        assert_eq!(b.free(a, 1), Err(BuddyError::WrongOrder));
        assert_eq!(b.free(a + 1, 0), Err(BuddyError::NotAllocated));
        b.free(a, 2).unwrap();
        assert_eq!(b.free(a, 2), Err(BuddyError::NotAllocated));
        assert_eq!(b.free(1000, 0), Err(BuddyError::NotAllocated));
        assert!(b.alloc(7).is_none());
    }

    /// Random allocation and release against a model: no overlap, nothing
    /// lost, and everything merges back when all blocks are returned.
    #[test]
    fn random_workload_matches_model() {
        let frames = 3 * (1 << MAX_ORDER) + 123;
        let mut b = new(frames);
        b.add_range(7, frames).unwrap();
        let total = b.free_frames();
        let mut owned = vec![false; frames];
        let mut live: Vec<(usize, usize)> = Vec::new();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..20_000 {
            if rand() % 3 != 0 || live.is_empty() {
                let order = (rand() % 6) as usize;
                if let Some(idx) = b.alloc(order) {
                    assert_eq!(idx % (1 << order), 0);
                    for f in &mut owned[idx..idx + (1 << order)] {
                        assert!(!*f, "frame allocated twice");
                        *f = true;
                    }
                    live.push((idx, order));
                }
            } else {
                let (idx, order) = live.swap_remove(rand() as usize % live.len());
                b.free(idx, order).unwrap();
                owned[idx..idx + (1 << order)].fill(false);
            }
            let used: usize = live.iter().map(|&(_, o)| 1usize << o).sum();
            assert_eq!(b.free_frames() + used, total);
        }
        for (idx, order) in live.drain(..) {
            b.free(idx, order).unwrap();
        }
        assert_eq!(b.free_frames(), total);
        assert_eq!(
            b.free_blocks()[MAX_ORDER],
            2,
            "free memory did not merge back"
        );
    }
}
