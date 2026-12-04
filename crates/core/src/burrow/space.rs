//! The block allocator's view in memory: which blocks cannot be handed out
//! right now.
//!
//! This is not the bitmap on disk. A block is busy here when the disk says
//! it is allocated, and also when it has been reserved for data that is
//! still being written, or freed by a transaction that is not yet durable
//! (handing it out again would let new data overwrite what a crash would
//! bring back). The bitmap on disk changes only inside transactions.

use alloc::vec;
use alloc::vec::Vec;

pub struct Allocator {
    busy: Vec<u64>,
    blocks: u64,
    free: u64,
    /// Where the last search ended: the next one starts here when the
    /// caller has no better idea.
    cursor: u64,
}

impl Allocator {
    /// An allocator for `blocks` blocks, all busy.
    pub fn new(blocks: u64) -> Self {
        Self {
            busy: vec![u64::MAX; blocks.div_ceil(64) as usize],
            blocks,
            free: 0,
            cursor: 0,
        }
    }

    pub fn free(&self) -> u64 {
        self.free
    }

    pub fn is_busy(&self, block: u64) -> bool {
        block >= self.blocks || self.busy[(block / 64) as usize] >> (block % 64) & 1 == 1
    }

    /// Marks `len` blocks from `start` busy. They must be free.
    pub fn take(&mut self, start: u64, len: u64) {
        for block in start..start + len {
            debug_assert!(!self.is_busy(block), "block {block} taken twice");
            self.busy[(block / 64) as usize] |= 1 << (block % 64);
        }
        self.free -= len;
    }

    /// Marks `len` blocks from `start` free. They must be busy.
    pub fn release(&mut self, start: u64, len: u64) {
        for block in start..start + len {
            debug_assert!(self.is_busy(block), "block {block} released twice");
            self.busy[(block / 64) as usize] &= !(1 << (block % 64));
        }
        self.free += len;
    }

    /// The first free block at or after `from`, below `end`.
    fn next_free(&self, from: u64, end: u64) -> Option<u64> {
        let mut block = from;
        while block < end {
            let word = self.busy[(block / 64) as usize] | ((1u64 << (block % 64)) - 1);
            if word != u64::MAX {
                let found = block / 64 * 64 + u64::from(word.trailing_ones());
                return (found < end).then_some(found);
            }
            block = (block / 64 + 1) * 64;
        }
        None
    }

    /// How many of the blocks from `start` are free, up to `max`.
    fn run(&self, start: u64, max: u64) -> u64 {
        let mut len = 0;
        while len < max && !self.is_busy(start + len) {
            len += 1;
        }
        len
    }

    /// Finds up to `want` contiguous free blocks, preferring the ones at
    /// `goal` (the block after a file's last one, so files grow in one
    /// piece), and takes them. Returns fewer than `want` when the first
    /// free run it finds is shorter: the caller asks again for the rest.
    pub fn allocate(&mut self, goal: Option<u64>, want: u64) -> Option<(u64, u64)> {
        if self.free == 0 || want == 0 {
            return None;
        }
        let from = goal.filter(|g| *g < self.blocks).unwrap_or(self.cursor);
        let start = self
            .next_free(from, self.blocks)
            .or_else(|| self.next_free(0, from))?;
        let len = self.run(start, want);
        self.take(start, len);
        self.cursor = start + len;
        if self.cursor >= self.blocks {
            self.cursor = 0;
        }
        Some((start, len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_follows_the_goal_and_wraps() {
        let mut a = Allocator::new(200);
        assert_eq!(a.allocate(None, 1), None, "everything starts busy");
        a.release(10, 20);
        a.release(100, 100);
        assert_eq!(a.free(), 120);
        assert_eq!(a.allocate(Some(12), 4), Some((12, 4)));
        assert_eq!(
            a.allocate(Some(16), 100),
            Some((16, 14)),
            "a run ends where the free space does"
        );
        assert_eq!(a.allocate(Some(150), 100), Some((150, 50)));
        assert_eq!(
            a.allocate(Some(199), 5),
            Some((10, 2)),
            "the search wraps to the start"
        );
        assert_eq!(a.allocate(None, 1000), Some((100, 50)));
        assert_eq!(a.free(), 0);
        assert_eq!(a.allocate(None, 1), None);
        assert!(
            a.is_busy(200) && a.is_busy(u64::MAX),
            "blocks past the end are never free"
        );
    }
}
