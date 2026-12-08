//! Buddy allocator over page frame indices.
//!
//! The allocator owns no memory: it tracks which frames of an index range are
//! free in a table of [`Meta`] the caller provides (a static array in the
//! kernel, a `Vec` in the tests). Free blocks of each order are doubly linked
//! through that table, so allocation and release are O(orders) with no heap.
//!
//! A free block is fresh or reported. Reported means the host was told it
//! is free and may have dropped the memory behind it (free page
//! reporting): it reads as zeros, or as anything, and costs the host
//! nothing until it is touched again. The allocator hands out fresh blocks
//! first, so reported memory stays with the host for as long as there is
//! other memory, and [`Buddy::take_unreported`] finds what to report next
//! without walking what was reported already. Being wrong about a block
//! costs only memory: a reported block taken for fresh is reported again,
//! never the other way around. Fresh and reported blocks do not merge, so
//! memory freed beside reported memory is handed out again before it, and
//! is reported once a whole block of the reporting size is free.

/// Largest block is `2^MAX_ORDER` frames: 4 MiB of 4 KiB frames, enough to
/// report free memory to the host in 2 MiB units.
pub const MAX_ORDER: usize = 10;
const ORDERS: usize = MAX_ORDER + 1;
const NIL: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    /// Not managed: a hole, firmware data, or memory not handed over yet.
    Reserved,
    /// First frame of a free block of `order` the host was not told of.
    Free,
    /// First frame of a free block of `order` the host was told of.
    Reported,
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
    /// Fresh free blocks of each order.
    heads: [u32; ORDERS],
    /// Reported free blocks of each order.
    reported_heads: [u32; ORDERS],
    /// Free blocks of each order, fresh and reported.
    free: [usize; ORDERS],
    /// Reported free blocks of each order.
    reported: [usize; ORDERS],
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
            reported_heads: [NIL; ORDERS],
            free: [0; ORDERS],
            reported: [0; ORDERS],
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

    /// Free frames the host was told of, in frames.
    pub fn reported_frames(&self) -> usize {
        self.reported
            .iter()
            .enumerate()
            .map(|(order, n)| n << order)
            .sum()
    }

    /// Free blocks of `min_order` or larger that the host was not told of.
    pub fn unreported_blocks(&self, min_order: usize) -> usize {
        (min_order.min(ORDERS)..ORDERS)
            .map(|o| self.free[o] - self.reported[o])
            .sum()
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
            self.insert_merging(at, order, false);
            at += 1 << order;
        }
        Ok(())
    }

    /// Allocates `2^order` contiguous frames and returns the index of the first.
    /// Fresh memory goes first, of any size: a reported block is taken
    /// only when no fresh one is large enough.
    pub fn alloc(&mut self, order: usize) -> Option<usize> {
        let (from, reported) = match (order..ORDERS).find(|&o| self.heads[o] != NIL) {
            Some(o) => (o, false),
            None => (
                (order..ORDERS).find(|&o| self.reported_heads[o] != NIL)?,
                true,
            ),
        };
        let idx = if reported {
            self.reported_heads[from]
        } else {
            self.heads[from]
        } as usize;
        self.unlink(idx, from);
        // Split down, giving the upper halves back as what they were.
        for o in (order..from).rev() {
            self.link(idx + (1 << o), o, reported);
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
        self.insert_merging(idx, order, false);
        Ok(())
    }

    /// Takes the largest fresh free block of `min_order` or larger, to
    /// tell the host of it: `(first frame, order)`. The block is the
    /// caller's until [`Buddy::put_reported`] gives it back, and nobody
    /// is handed it meanwhile.
    pub fn take_unreported(&mut self, min_order: usize) -> Option<(usize, usize)> {
        let order = (min_order..ORDERS).rev().find(|&o| self.heads[o] != NIL)?;
        let idx = self.heads[order] as usize;
        self.unlink(idx, order);
        let m = &mut self.meta.as_mut()[idx];
        m.state = State::Allocated;
        m.order = order as u8;
        Some((idx, order))
    }

    /// Gives back a block from [`Buddy::take_unreported`] the host was
    /// told of. It merges with reported buddies only.
    pub fn put_reported(&mut self, idx: usize, order: usize) -> Result<(), BuddyError> {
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
        self.insert_merging(idx, order, true);
        Ok(())
    }

    /// Frees the block at `idx`, merging it with its buddy while that is
    /// free and in the same state. A fresh block never joins a reported
    /// one: the result would be handed out first as fresh while most of
    /// it is memory the host dropped, so every allocation would fault it
    /// back in, and the whole would be reported again two seconds later.
    /// A stream of packets did exactly that and lost a quarter of its rate.
    fn insert_merging(&mut self, mut idx: usize, mut order: usize, reported: bool) {
        let same = if reported {
            State::Reported
        } else {
            State::Free
        };
        while order < MAX_ORDER {
            let buddy = idx ^ (1 << order);
            let Some(b) = self.meta.as_ref().get(buddy) else {
                break;
            };
            if b.state != same || b.order as usize != order {
                break;
            }
            self.unlink(buddy, order);
            let (low, high) = (idx.min(buddy), idx.max(buddy));
            self.meta.as_mut()[high].state = State::Tail;
            idx = low;
            order += 1;
        }
        self.link(idx, order, reported);
    }

    fn link(&mut self, idx: usize, order: usize, reported: bool) {
        let heads = if reported {
            &mut self.reported_heads
        } else {
            &mut self.heads
        };
        let head = heads[order];
        heads[order] = idx as u32;
        let meta = self.meta.as_mut();
        meta[idx] = Meta {
            next: head,
            prev: NIL,
            order: order as u8,
            state: if reported {
                State::Reported
            } else {
                State::Free
            },
        };
        if head != NIL {
            meta[head as usize].prev = idx as u32;
        }
        self.free[order] += 1;
        if reported {
            self.reported[order] += 1;
        }
    }

    fn unlink(&mut self, idx: usize, order: usize) {
        let meta = self.meta.as_mut();
        let Meta {
            next, prev, state, ..
        } = meta[idx];
        let reported = state == State::Reported;
        debug_assert!(reported || state == State::Free);
        if prev != NIL {
            meta[prev as usize].next = next;
        }
        if next != NIL {
            meta[next as usize].prev = prev;
        }
        meta[idx].state = State::Tail;
        let heads = if reported {
            &mut self.reported_heads
        } else {
            &mut self.heads
        };
        if prev == NIL {
            heads[order] = next;
        }
        self.free[order] -= 1;
        if reported {
            self.reported[order] -= 1;
        }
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

    /// The host is told of each free block once; what was reported is
    /// handed out last; a block freed beside a reported one stays apart
    /// from it, and is reported on its own.
    #[test]
    fn reports_each_free_block_once() {
        let mut b = new(4 << MAX_ORDER);
        b.add_range(0, 4 << MAX_ORDER).unwrap();
        assert_eq!(b.unreported_blocks(9), 4);
        let mut told = Vec::new();
        while let Some((idx, order)) = b.take_unreported(9) {
            assert_eq!(order, MAX_ORDER);
            told.push(idx);
        }
        assert_eq!(told.len(), 4);
        assert_eq!(
            b.free_frames(),
            0,
            "nobody is handed a block being reported"
        );
        assert!(b.alloc(0).is_none());
        for &idx in &told {
            b.put_reported(idx, MAX_ORDER).unwrap();
        }
        assert_eq!(b.reported_frames(), 4 << MAX_ORDER);
        assert_eq!(b.unreported_blocks(9), 0);
        assert!(b.take_unreported(9).is_none(), "nothing is reported twice");

        // A reported block is split for want of fresh ones; its halves stay
        // reported, and the one handed out is not counted.
        let a = b.alloc(MAX_ORDER - 1).unwrap();
        assert_eq!(
            b.reported_frames(),
            (4 << MAX_ORDER) - (1 << (MAX_ORDER - 1))
        );
        assert!(b.take_unreported(9).is_none());
        // Freed, it is fresh and does not join its reported buddy; told
        // of, it does.
        b.free(a, MAX_ORDER - 1).unwrap();
        assert_eq!(b.unreported_blocks(9), 1);
        assert_eq!(
            b.reported_frames(),
            (4 << MAX_ORDER) - (1 << (MAX_ORDER - 1))
        );
        let (idx, order) = b.take_unreported(9).unwrap();
        assert_eq!((idx, order), (a, MAX_ORDER - 1));
        b.put_reported(idx, order).unwrap();
        assert_eq!(b.reported_frames(), 4 << MAX_ORDER);
        assert_eq!(b.free_blocks()[MAX_ORDER], 4);
    }

    #[test]
    fn fresh_memory_is_handed_out_before_reported_memory() {
        let mut b = new(2 << MAX_ORDER);
        b.add_range(0, 2 << MAX_ORDER).unwrap();
        let (idx, order) = b.take_unreported(9).unwrap();
        b.put_reported(idx, order).unwrap();
        for _ in 0..(1 << MAX_ORDER) {
            let f = b.alloc(0).unwrap();
            assert!(
                !(idx..idx + (1 << MAX_ORDER)).contains(&f),
                "reported frame {f} handed out while fresh ones are free"
            );
        }
        let f = b.alloc(0).unwrap();
        assert!((idx..idx + (1 << MAX_ORDER)).contains(&f));
    }

    /// A block out for reporting is not merged with a buddy freed
    /// meanwhile, nor after: given back it is reported, its buddy fresh.
    #[test]
    fn a_block_reported_stays_apart_from_a_fresh_buddy() {
        let mut b = new(1 << MAX_ORDER);
        b.add_range(0, 1 << MAX_ORDER).unwrap();
        let low = b.alloc(MAX_ORDER - 1).unwrap();
        let (high, order) = b.take_unreported(MAX_ORDER - 1).unwrap();
        assert_eq!(order, MAX_ORDER - 1);
        b.free(low, MAX_ORDER - 1).unwrap();
        assert_eq!(b.free_blocks()[MAX_ORDER - 1], 1);
        assert_eq!(b.put_reported(high, MAX_ORDER), Err(BuddyError::WrongOrder));
        assert_eq!(
            b.put_reported(high + 1, order),
            Err(BuddyError::NotAllocated)
        );
        b.put_reported(high, order).unwrap();
        assert_eq!(b.free_blocks()[MAX_ORDER - 1], 2);
        assert_eq!(b.reported_frames(), 1 << (MAX_ORDER - 1));
        assert_eq!(b.put_reported(high, order), Err(BuddyError::NotAllocated));
        // The fresh half goes first.
        assert_eq!(b.alloc(MAX_ORDER - 1), Some(low));
    }

    /// Pages taken from reported memory and freed again are what is
    /// handed out next, and nothing of the reported block around them is
    /// taken for fresh. They used to merge with it into a fresh 4 MiB
    /// block: handed out first, faulted back in page by page, and
    /// reported again whole.
    #[test]
    fn pages_freed_beside_reported_memory_do_not_make_it_fresh() {
        let mut b = new(1 << MAX_ORDER);
        b.add_range(0, 1 << MAX_ORDER).unwrap();
        let (idx, order) = b.take_unreported(9).unwrap();
        b.put_reported(idx, order).unwrap();
        let x = b.alloc(0).unwrap();
        let y = b.alloc(0).unwrap();
        b.free(y, 0).unwrap();
        b.free(x, 0).unwrap();
        assert_eq!(b.reported_frames(), (1 << MAX_ORDER) - 2);
        assert_eq!(b.unreported_blocks(0), 1);
        assert_eq!(b.unreported_blocks(9), 0, "nothing to report again");
        for _ in 0..2 {
            let f = b.alloc(0).unwrap();
            assert!(f == x || f == y, "frame {f} taken before the freed ones");
        }
    }

    /// Random allocation and release against a model: no overlap, nothing
    /// lost, and everything merges back when all blocks are returned.
    #[test]
    #[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
    fn random_workload_matches_model() {
        let frames = 3 * (1 << MAX_ORDER) + 123;
        let mut b = new(frames);
        b.add_range(7, frames).unwrap();
        let total = b.free_frames();
        let mut owned = vec![false; frames];
        let mut live: Vec<(usize, usize)> = Vec::new();
        // Blocks out for reporting.
        let mut out: Vec<(usize, usize)> = Vec::new();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let take = |owned: &mut [bool], idx: usize, order: usize| {
            assert_eq!(idx % (1 << order), 0);
            for f in &mut owned[idx..idx + (1 << order)] {
                assert!(!*f, "frame handed out twice");
                *f = true;
            }
        };
        for _ in 0..40_000 {
            match rand() % 8 {
                0..=4 if !live.is_empty() || rand() % 2 == 0 => {
                    let order = (rand() % 6) as usize;
                    if let Some(idx) = b.alloc(order) {
                        take(&mut owned, idx, order);
                        live.push((idx, order));
                    }
                }
                6 => {
                    if let Some((idx, order)) = b.take_unreported((rand() % 8) as usize + 3) {
                        take(&mut owned, idx, order);
                        out.push((idx, order));
                    }
                }
                7 if !out.is_empty() => {
                    let (idx, order) = out.swap_remove(rand() as usize % out.len());
                    b.put_reported(idx, order).unwrap();
                    owned[idx..idx + (1 << order)].fill(false);
                }
                _ if !live.is_empty() => {
                    let (idx, order) = live.swap_remove(rand() as usize % live.len());
                    b.free(idx, order).unwrap();
                    owned[idx..idx + (1 << order)].fill(false);
                }
                _ => {}
            }
            let used: usize = live.iter().chain(&out).map(|&(_, o)| 1usize << o).sum();
            assert_eq!(b.free_frames() + used, total);
            assert!(b.reported_frames() <= b.free_frames());
        }
        for (idx, order) in out.drain(..) {
            b.put_reported(idx, order).unwrap();
        }
        for (idx, order) in live.drain(..) {
            b.free(idx, order).unwrap();
        }
        assert_eq!(b.free_frames(), total);
        // Fresh and reported blocks stay apart; reported all, they merge.
        while let Some((idx, order)) = b.take_unreported(0) {
            b.put_reported(idx, order).unwrap();
        }
        assert_eq!(b.reported_frames(), total);
        assert_eq!(
            b.free_blocks()[MAX_ORDER],
            2,
            "free memory did not merge back"
        );
    }
}
