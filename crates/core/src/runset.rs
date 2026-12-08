//! A set of numbers kept as the runs they make.
//!
//! What the page cache keeps its dirty pages in: a file written in order
//! dirties one long run, which costs one entry here however long it is,
//! and adding the next page to it touches no other memory. A set written
//! all over holds one run per page and costs a binary search and a move
//! of the runs after it: with the few thousand pages a file is allowed
//! dirty before it is written back, less than a tree's allocations.

use alloc::vec::Vec;

/// Runs `start..end`, in order, none empty, none touching the next.
#[derive(Debug, Default, Clone)]
pub struct RunSet {
    runs: Vec<(u32, u32)>,
    len: usize,
}

impl RunSet {
    pub const fn new() -> Self {
        RunSet {
            runs: Vec::new(),
            len: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// How many numbers are in the set.
    pub fn len(&self) -> usize {
        self.len
    }

    /// The index of the first run that ends after `n`.
    fn find(&self, n: u32) -> usize {
        self.runs.partition_point(|&(_, end)| end <= n)
    }

    pub fn contains(&self, n: u32) -> bool {
        self.runs
            .get(self.find(n))
            .is_some_and(|&(start, _)| start <= n)
    }

    /// Adds `n`; whether it was not there. `u32::MAX` is never in a set:
    /// no run could end after it.
    pub fn insert(&mut self, n: u32) -> bool {
        if n == u32::MAX {
            return false;
        }
        // In order, which is the case worth being fast for.
        if let Some(last) = self.runs.last_mut()
            && last.1 == n
        {
            last.1 = n + 1;
            self.len += 1;
            return true;
        }
        let i = self.find(n);
        if self.runs.get(i).is_some_and(|&(start, _)| start <= n) {
            return false;
        }
        let after = self.runs.get(i).is_some_and(|&(start, _)| start == n + 1);
        let before = i > 0 && self.runs[i - 1].1 == n;
        match (before, after) {
            (true, true) => {
                self.runs[i - 1].1 = self.runs[i].1;
                self.runs.remove(i);
            }
            (true, false) => self.runs[i - 1].1 = n + 1,
            (false, true) => self.runs[i].0 = n,
            (false, false) => self.runs.insert(i, (n, n + 1)),
        }
        self.len += 1;
        true
    }

    /// Takes `n` out; whether it was there.
    pub fn remove(&mut self, n: u32) -> bool {
        let i = self.find(n);
        let Some(&(start, end)) = self.runs.get(i).filter(|&&(start, _)| start <= n) else {
            return false;
        };
        match (start == n, end == n + 1) {
            (true, true) => {
                self.runs.remove(i);
            }
            (true, false) => self.runs[i].0 = n + 1,
            (false, true) => self.runs[i].1 = n,
            (false, false) => {
                self.runs[i].1 = n;
                self.runs.insert(i + 1, (n + 1, end));
            }
        }
        self.len -= 1;
        true
    }

    /// The number with `n` smaller ones before it in the set.
    pub fn nth(&self, mut n: usize) -> Option<u32> {
        for &(start, end) in &self.runs {
            let here = (end - start) as usize;
            if n < here {
                return Some(start + n as u32);
            }
            n -= here;
        }
        None
    }

    /// Takes out every number below `limit` and returns them in order.
    pub fn take_below(&mut self, limit: u32) -> Vec<u32> {
        let mut taken = Vec::new();
        let mut whole = 0;
        for run in &mut self.runs {
            if run.0 >= limit {
                break;
            }
            let end = run.1.min(limit);
            taken.extend(run.0..end);
            if end == run.1 {
                whole += 1;
            } else {
                run.0 = end;
            }
        }
        self.runs.drain(..whole);
        self.len -= taken.len();
        taken
    }

    /// Takes out every number from `keep` on; how many there were.
    pub fn truncate_from(&mut self, keep: u32) -> usize {
        let i = self.find(keep);
        let mut gone: usize = self.runs[i..]
            .iter()
            .map(|&(start, end)| (end - start) as usize)
            .sum();
        let cut = self.runs.get(i).is_some_and(|&(start, _)| start < keep);
        if cut {
            gone -= (keep - self.runs[i].0) as usize;
            self.runs[i].1 = keep;
        }
        self.runs.truncate(i + usize::from(cut));
        self.len -= gone;
        gone
    }

    /// How many runs the set is kept as: for tests of the claim above.
    pub fn runs(&self) -> usize {
        self.runs.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeSet;

    /// A small generator: the tests must be the same every time.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
    }

    fn same(set: &RunSet, model: &BTreeSet<u32>) {
        assert_eq!(set.len(), model.len());
        assert_eq!(set.is_empty(), model.is_empty());
        let mut all = set.clone();
        assert_eq!(
            all.take_below(u32::MAX),
            model.iter().copied().collect::<Vec<_>>()
        );
        // Runs never touch: fewer of them than numbers unless all alone.
        for pair in set.runs.windows(2) {
            assert!(
                pair[0].0 < pair[0].1 && pair[0].1 < pair[1].0,
                "{:?}",
                set.runs
            );
        }
    }

    #[test]
    fn in_order_is_one_run() {
        let mut set = RunSet::new();
        for n in 10..100_000 {
            assert!(set.insert(n));
        }
        assert_eq!((set.runs(), set.len()), (1, 99_990));
        assert!(!set.insert(500));
        assert_eq!(set.nth(0), Some(10));
        assert_eq!(set.nth(99_989), Some(99_999));
        assert_eq!(set.nth(99_990), None);
        assert_eq!(set.take_below(20), (10..20).collect::<Vec<_>>());
        assert_eq!(set.truncate_from(30), 99_970);
        assert_eq!((set.runs(), set.len()), (1, 10));
    }

    #[test]
    fn the_largest_number_is_refused() {
        let mut set = RunSet::new();
        assert!(!set.insert(u32::MAX));
        assert!(set.insert(u32::MAX - 1));
        assert!(set.contains(u32::MAX - 1) && !set.contains(u32::MAX));
        assert_eq!(set.len(), 1);
    }

    #[test]
    #[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
    fn as_a_set_whatever_is_done() {
        let mut rng = Rng(7);
        for round in 0..200 {
            let mut set = RunSet::new();
            let mut model = BTreeSet::new();
            // A small range, so that runs meet, split and join.
            let span = 8 + rng.next() % 200;
            for _ in 0..400 {
                let n = rng.next() % span;
                match rng.next() % 10 {
                    0..=4 => assert_eq!(set.insert(n), model.insert(n), "insert {n}"),
                    5..=7 => assert_eq!(set.remove(n), model.remove(&n), "remove {n}"),
                    8 => {
                        let taken = set.take_below(n);
                        let expect: Vec<u32> = model.range(..n).copied().collect();
                        assert_eq!(taken, expect, "take below {n}");
                        model = model.split_off(&n);
                    }
                    _ => {
                        let gone = model.split_off(&n).len();
                        assert_eq!(set.truncate_from(n), gone, "truncate from {n}");
                    }
                }
                assert_eq!(set.contains(n), model.contains(&n));
                let k = (rng.next() % (span + 2)) as usize;
                assert_eq!(set.nth(k), model.iter().nth(k).copied(), "round {round}");
                same(&set, &model);
            }
        }
    }
}
