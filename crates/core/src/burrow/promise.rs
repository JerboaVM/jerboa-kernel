//! Space set aside for files (`fallocate`): the holes a file was promised
//! blocks for, so that a write there does not find the disk full.
//!
//! The promise is kept in memory, as blocks nobody else is given. The disk
//! does not know of it, and with the machine it ends.

use alloc::collections::BTreeMap;

/// Stretches of blocks, by where each starts; they never touch.
#[derive(Default)]
struct Ranges(BTreeMap<u32, u32>);

impl Ranges {
    /// Runs `f` on the parts of `start..end` that are in here.
    fn each(&self, start: u32, end: u32, mut f: impl FnMut(u32, u32)) {
        let first = self
            .0
            .range(..=start)
            .next_back()
            .map_or(start, |(s, _)| *s);
        for (&s, &e) in self.0.range(first..end) {
            let (s, e) = (s.max(start), e.min(end));
            if s < e {
                f(s, e);
            }
        }
    }

    fn count(&self, start: u32, end: u32) -> u64 {
        let mut n = 0;
        self.each(start, end, |s, e| n += u64::from(e - s));
        n
    }

    /// Takes `start..end` out. Returns how much of it was in.
    fn remove(&mut self, start: u32, end: u32) -> u64 {
        let mut n = 0;
        while let Some((&s, &e)) = self.0.range(..end).next_back()
            && e > start
            && start < end
        {
            self.0.remove(&s);
            if e > end {
                self.0.insert(end, e);
            }
            if s < start {
                self.0.insert(s, start);
            }
            n += u64::from(e.min(end) - s.max(start));
        }
        n
    }

    /// Puts `start..end` in. Returns how much of it was not.
    fn insert(&mut self, start: u32, end: u32) -> u64 {
        if start >= end {
            return 0;
        }
        let had = self.remove(start, end);
        let (mut from, mut to) = (start, end);
        if let Some((&s, &e)) = self.0.range(..start).next_back()
            && e == start
        {
            from = s;
        }
        if let Some(e) = self.0.remove(&end) {
            to = e;
        }
        self.0.insert(from, to);
        u64::from(end - start) - had
    }
}

#[derive(Default)]
struct File {
    holes: Ranges,
    blocks: u64,
    /// Blocks kept besides: for the runs that will fill the holes, each
    /// of which holds one back, and for the extents they add.
    spare: u64,
}

/// What files were promised, by inode. Every number returned is of
/// blocks that begin or cease to be kept from others.
#[derive(Default)]
pub(crate) struct Promises(BTreeMap<u32, File>);

/// Runs of one file that can be on their way at once with nothing else
/// free on the disk.
const RUNS: u64 = 64;

/// What is kept besides the blocks of a promise of `blocks`.
fn spare_for(blocks: u64) -> u64 {
    blocks.min(RUNS) + blocks / 128
}

impl Promises {
    /// What promising `blocks` more to `ino` keeps, all in all.
    pub fn cost(&self, ino: u32, blocks: u64) -> u64 {
        let (had, spare) = self.0.get(&ino).map_or((0, 0), |f| (f.blocks, f.spare));
        blocks + spare_for(had + blocks).saturating_sub(spare)
    }

    /// Runs `f` on the parts of `start..end` promised to `ino`.
    pub fn each(&self, ino: u32, start: u32, end: u32, f: impl FnMut(u32, u32)) {
        if let Some(file) = self.0.get(&ino) {
            file.holes.each(start, end, f);
        }
    }

    /// How many blocks from `start` to `end` are promised already.
    pub fn count(&self, ino: u32, start: u32, end: u32) -> u64 {
        self.0.get(&ino).map_or(0, |f| f.holes.count(start, end))
    }

    /// Blocks promised to `ino`.
    pub fn of(&self, ino: u32) -> u64 {
        self.0.get(&ino).map_or(0, |f| f.blocks)
    }

    pub fn add(&mut self, ino: u32, start: u32, end: u32) -> u64 {
        let file = self.0.entry(ino).or_default();
        let new = file.holes.insert(start, end);
        file.blocks += new;
        let spare = spare_for(file.blocks).max(file.spare);
        let more = spare - file.spare;
        file.spare = spare;
        new + more
    }

    /// The promise of `start..end` is over: kept, or given up.
    pub fn end(&mut self, ino: u32, start: u32, end: u32) -> u64 {
        let Some(file) = self.0.get_mut(&ino) else {
            return 0;
        };
        let gone = file.holes.remove(start, end);
        file.blocks -= gone;
        if file.blocks > 0 {
            return gone;
        }
        let spare = file.spare;
        self.0.remove(&ino);
        gone + spare
    }

    /// Takes the block a run holds back from what was kept for that.
    pub fn take_spare(&mut self, ino: u32) -> bool {
        match self.0.get_mut(&ino) {
            Some(file) if file.spare > 0 => {
                file.spare -= 1;
                true
            }
            _ => false,
        }
    }

    /// Keeps for later runs what `runs` of them held back, as far as
    /// some is missing. Returns how many were kept.
    pub fn return_spare(&mut self, ino: u32, runs: u64) -> u64 {
        let Some(file) = self.0.get_mut(&ino) else {
            return 0;
        };
        let kept = spare_for(file.blocks).saturating_sub(file.spare).min(runs);
        file.spare += kept;
        kept
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeSet;

    #[test]
    fn ranges_agree_with_a_set() {
        let mut ranges = Ranges::default();
        let mut set = BTreeSet::new();
        let mut seed = 7u32;
        let mut rand = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) % n
        };
        for _ in 0..4000 {
            let start = rand(60);
            let end = start + rand(12);
            let range = start..end;
            match rand(3) {
                0 => {
                    let new = range.filter(|n| set.insert(*n)).count();
                    assert_eq!(ranges.insert(start, end), new as u64);
                }
                1 => {
                    let gone = range.filter(|n| set.remove(n)).count();
                    assert_eq!(ranges.remove(start, end), gone as u64);
                }
                _ => {
                    let there = range.filter(|n| set.contains(n)).count();
                    assert_eq!(ranges.count(start, end), there as u64);
                }
            }
            assert_eq!(ranges.count(0, 100), set.len() as u64);
            // Pieces that touch are one.
            let mut last = None;
            for (&s, &e) in &ranges.0 {
                assert!(s < e && last.is_none_or(|l| l < s));
                last = Some(e);
            }
        }
    }
}
