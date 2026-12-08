//! The locks programs put on files: `flock`, which locks a whole file for
//! an open file, and the record locks of `fcntl`, which lock ranges of
//! bytes for a process or for an open file.
//!
//! This is the bookkeeping for one file: who holds what, and whether a
//! request can be granted. Sleeping until it can, and forgetting the locks
//! of whoever goes away, is the kernel's part.

use alloc::vec::Vec;

/// The most ranges one file keeps. A program that locks every other byte
/// of a file gets `ENOLCK` here, not the kernel's memory.
pub const MAX_RANGES: usize = 4096;

/// Who holds a record lock.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Owner {
    /// A process: the classic locks, which its `fork` does not inherit and
    /// which go when it closes any descriptor of the file.
    Process(u32),
    /// An open file: the "open file description" locks, shared by every
    /// descriptor of it, in whatever process.
    Description(u64),
}

/// A locked range of bytes, both ends included.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Range {
    pub start: u64,
    pub end: u64,
    pub exclusive: bool,
    pub owner: Owner,
}

impl Range {
    fn overlaps(&self, start: u64, end: u64) -> bool {
        self.start <= end && start <= self.end
    }
}

/// Why a lock was not set.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// Somebody else holds this.
    Held(Range),
    /// The file has [`MAX_RANGES`] ranges already.
    Full,
}

/// The range a `struct flock` names: `len` bytes from `base + start`,
/// backwards if `len` is negative, to the end of whatever the file grows
/// to if it is zero. `None` if it starts before the file does or does not
/// fit the numbers.
pub fn span(base: i64, start: i64, len: i64) -> Option<(u64, u64)> {
    let at = base.checked_add(start)?;
    let (first, last) = match len {
        0 => (at, i64::MAX),
        1.. => (at, at.checked_add(len - 1)?),
        _ => (at.checked_add(len)?, at.checked_sub(1)?),
    };
    if first < 0 || last < first {
        return None;
    }
    // Linux has no byte past the largest offset: a range that reaches it
    // reaches the end.
    let last = if last == i64::MAX {
        u64::MAX
    } else {
        last as u64
    };
    Some((first as u64, last))
}

/// The locks on one file.
#[derive(Default, Debug)]
pub struct Locks {
    /// Record locks, in no order. One owner's ranges never overlap.
    ranges: Vec<Range>,
    /// `flock` locks: the open file and whether it excludes the others.
    whole: Vec<(u64, bool)>,
}

impl Locks {
    pub const fn new() -> Self {
        Self {
            ranges: Vec::new(),
            whole: Vec::new(),
        }
    }

    /// Nobody holds anything: the file needs no entry.
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty() && self.whole.is_empty()
    }

    /// The record locks, for whoever checks them.
    pub fn ranges(&self) -> &[Range] {
        &self.ranges
    }

    /// A lock of somebody else that stands in the way of this one.
    pub fn conflict(&self, owner: Owner, start: u64, end: u64, exclusive: bool) -> Option<Range> {
        self.ranges
            .iter()
            .find(|r| r.owner != owner && r.overlaps(start, end) && (exclusive || r.exclusive))
            .copied()
    }

    /// Sets (`Some(exclusive)`) or removes (`None`) the owner's lock on a
    /// range. What the owner held there before is replaced: the new range
    /// cuts through the old ones, as POSIX says. Nothing changes if it is
    /// refused.
    pub fn set(
        &mut self,
        owner: Owner,
        start: u64,
        end: u64,
        mode: Option<bool>,
    ) -> Result<(), Refused> {
        if let Some(exclusive) = mode
            && let Some(held) = self.conflict(owner, start, end, exclusive)
        {
            return Err(Refused::Held(held));
        }
        // Cutting one range in two and adding the new one is the most this
        // can grow by.
        if self.ranges.len() + 2 > MAX_RANGES {
            return Err(Refused::Full);
        }
        let mut kept = Vec::new();
        self.ranges.retain(|r| {
            if r.owner != owner || !r.overlaps(start, end) {
                return true;
            }
            if r.start < start {
                kept.push(Range {
                    end: start - 1,
                    ..*r
                });
            }
            if r.end > end {
                kept.push(Range {
                    start: end + 1,
                    ..*r
                });
            }
            false
        });
        self.ranges.append(&mut kept);
        if let Some(exclusive) = mode {
            let mut new = Range {
                start,
                end,
                exclusive,
                owner,
            };
            // Neighbours of the same kind become one range, so that
            // locking a file piece by piece does not fill the table.
            self.ranges.retain(|r| {
                let touches = r.owner == owner
                    && r.exclusive == exclusive
                    && r.start <= new.end.saturating_add(1)
                    && new.start <= r.end.saturating_add(1);
                if touches {
                    new.start = new.start.min(r.start);
                    new.end = new.end.max(r.end);
                }
                !touches
            });
            self.ranges.push(new);
        }
        Ok(())
    }

    /// Takes (`Some(exclusive)`) or gives up (`None`) the `flock` lock of
    /// an open file. Returns whether it was done; if not, the open file
    /// holds no lock, whatever it held: a lock is changed by giving it up
    /// and taking the other, and somebody may get in between.
    pub fn flock(&mut self, description: u64, mode: Option<bool>) -> bool {
        let Some(exclusive) = mode else {
            self.whole.retain(|(d, _)| *d != description);
            return true;
        };
        if self.whole.contains(&(description, exclusive)) {
            return true;
        }
        self.whole.retain(|(d, _)| *d != description);
        if self.whole.iter().any(|(_, held)| exclusive || *held) {
            return false;
        }
        self.whole.push((description, exclusive));
        true
    }

    /// Forgets every record lock of an owner. Returns whether there was
    /// one, which is when somebody waiting may now go on.
    pub fn release(&mut self, owner: Owner) -> bool {
        let before = self.ranges.len();
        self.ranges.retain(|r| r.owner != owner);
        self.ranges.len() != before
    }

    /// Forgets everything an open file held, of both kinds. Returns
    /// whether there was anything.
    pub fn release_description(&mut self, description: u64) -> bool {
        let before = self.whole.len();
        self.whole.retain(|(d, _)| *d != description);
        let whole = self.whole.len() != before;
        self.release(Owner::Description(description)) || whole
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    const A: Owner = Owner::Process(1);
    const B: Owner = Owner::Process(2);
    const D: Owner = Owner::Description(7);

    fn of(locks: &Locks, owner: Owner) -> Vec<(u64, u64, bool)> {
        let mut v: Vec<_> = locks
            .ranges()
            .iter()
            .filter(|r| r.owner == owner)
            .map(|r| (r.start, r.end, r.exclusive))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_span_is_what_the_structure_says() {
        assert_eq!(span(0, 10, 5), Some((10, 14)));
        assert_eq!(span(100, -10, 5), Some((90, 94)));
        // Zero: to the end, however far that gets.
        assert_eq!(span(0, 10, 0), Some((10, u64::MAX)));
        // Negative: the bytes before.
        assert_eq!(span(0, 10, -4), Some((6, 9)));
        assert_eq!(span(0, 0, i64::MAX), Some((0, i64::MAX as u64 - 1)));
    }

    #[test]
    fn a_span_before_the_file_or_past_the_numbers_is_none() {
        assert_eq!(span(0, -1, 1), None);
        assert_eq!(span(0, 3, -4), None);
        assert_eq!(span(i64::MAX, 1, 1), None);
        assert_eq!(span(0, i64::MAX, 2), None);
        assert_eq!(span(0, 0, i64::MIN), None);
        assert_eq!(span(0, 0, -1), None);
    }

    #[test]
    fn readers_share_and_a_writer_excludes() {
        let mut l = Locks::new();
        l.set(A, 0, 99, Some(false)).unwrap();
        l.set(B, 50, 149, Some(false)).unwrap();
        let held = l.set(D, 90, 90, Some(true)).unwrap_err();
        assert!(matches!(held, Refused::Held(r) if r.owner == A || r.owner == B));
        // Outside what the others hold, a writer is welcome.
        l.set(D, 150, 200, Some(true)).unwrap();
        assert!(matches!(
            l.set(A, 200, 300, Some(false)),
            Err(Refused::Held(r)) if r.owner == D && (r.start, r.end) == (150, 200)
        ));
        assert_eq!(l.conflict(A, 201, 300, true), None);
    }

    #[test]
    fn an_owner_never_stands_in_its_own_way() {
        let mut l = Locks::new();
        l.set(A, 0, 99, Some(true)).unwrap();
        l.set(A, 50, 60, Some(false)).unwrap();
        assert_eq!(
            of(&l, A),
            vec![(0, 49, true), (50, 60, false), (61, 99, true)]
        );
        // And the reader in the middle lets another reader in, only there.
        l.set(B, 50, 60, Some(false)).unwrap();
        assert!(l.set(B, 49, 60, Some(false)).is_err());
    }

    #[test]
    fn unlocking_cuts_a_hole_and_locking_joins_neighbours() {
        let mut l = Locks::new();
        l.set(A, 0, u64::MAX, Some(true)).unwrap();
        l.set(A, 10, 19, None).unwrap();
        assert_eq!(of(&l, A), vec![(0, 9, true), (20, u64::MAX, true)]);
        l.set(B, 10, 19, Some(true)).unwrap();
        l.set(B, 10, 19, None).unwrap();
        l.set(A, 10, 19, Some(true)).unwrap();
        assert_eq!(of(&l, A), vec![(0, u64::MAX, true)]);
        // Piece by piece is one range in the end.
        let mut l = Locks::new();
        for i in 0..1000u64 {
            l.set(A, i * 10, i * 10 + 9, Some(false)).unwrap();
        }
        assert_eq!(of(&l, A), vec![(0, 9999, false)]);
    }

    #[test]
    fn a_refused_lock_changes_nothing() {
        let mut l = Locks::new();
        l.set(A, 0, 9, Some(true)).unwrap();
        l.set(B, 20, 29, Some(true)).unwrap();
        // A asks for a range that would swallow its own and runs into B's.
        assert!(l.set(A, 0, 25, Some(false)).is_err());
        assert_eq!(of(&l, A), vec![(0, 9, true)]);
        assert_eq!(of(&l, B), vec![(20, 29, true)]);
    }

    #[test]
    #[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
    fn the_table_of_a_file_has_an_end() {
        let mut l = Locks::new();
        let mut refused = None;
        for i in 0..MAX_RANGES as u64 {
            // Every other byte: nothing joins.
            if let Err(e) = l.set(A, i * 2, i * 2, Some(true)) {
                refused = Some((i, e));
                break;
            }
        }
        let (at, why) = refused.expect("the table fills");
        assert_eq!(why, Refused::Full);
        assert!(l.ranges().len() <= MAX_RANGES && at as usize >= MAX_RANGES - 2);
        // Unlocking is refused too when it could need a range more: say so
        // rather than grow. Giving everything up always works.
        assert!(l.release(A));
        assert!(l.is_empty());
    }

    #[test]
    fn release_takes_one_owner_and_says_if_there_was_anything() {
        let mut l = Locks::new();
        l.set(A, 0, 9, Some(true)).unwrap();
        l.set(D, 20, 29, Some(true)).unwrap();
        assert!(!l.release(B));
        assert!(l.release(A));
        assert!(!l.is_empty());
        assert!(l.release_description(7));
        assert!(!l.release_description(7));
        assert!(l.is_empty());
    }

    #[test]
    fn flock_is_per_open_file_and_apart_from_record_locks() {
        let mut l = Locks::new();
        assert!(l.flock(1, Some(false)));
        assert!(l.flock(2, Some(false)));
        assert!(!l.flock(3, Some(true)));
        // Record locks do not see it, nor it them.
        l.set(A, 0, u64::MAX, Some(true)).unwrap();
        assert!(l.flock(3, Some(false)));
        assert!(l.flock(1, None));
        assert!(l.flock(2, None));
        // Taking again what is held is nothing.
        assert!(l.flock(3, Some(false)));
        assert!(l.flock(3, Some(true)));
        assert!(!l.flock(1, Some(false)));
    }

    #[test]
    fn a_flock_that_cannot_be_changed_is_lost() {
        let mut l = Locks::new();
        assert!(l.flock(1, Some(false)));
        assert!(l.flock(2, Some(false)));
        // 1 wants it all, 2 is in the way, and 1 is left with nothing.
        assert!(!l.flock(1, Some(true)));
        assert!(l.flock(2, Some(true)));
    }

    /// Against the plainest model there is: who holds each byte.
    #[test]
    #[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
    fn ranges_agree_with_a_model_byte_by_byte() {
        const SIZE: usize = 64;
        let owners = [A, B, D];
        let mut model = [[None::<bool>; SIZE]; 3];
        let mut l = Locks::new();
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for _ in 0..20_000 {
            let who = next(3) as usize;
            let start = next(SIZE as u64) as usize;
            let end = start + next((SIZE - start) as u64) as usize;
            let mode = match next(3) {
                0 => None,
                1 => Some(false),
                _ => Some(true),
            };
            let blocked = mode.is_some_and(|exclusive| {
                (0..3).filter(|o| *o != who).any(|o| {
                    model[o][start..=end]
                        .iter()
                        .any(|held| held.is_some_and(|h| h || exclusive))
                })
            });
            let got = l.set(owners[who], start as u64, end as u64, mode);
            assert_eq!(got.is_err(), blocked, "{who} {start}..={end} {mode:?}");
            if !blocked {
                model[who][start..=end].fill(mode);
            }
            for (o, bytes) in model.iter().enumerate() {
                let mut seen = [None::<bool>; SIZE];
                for r in l.ranges().iter().filter(|r| r.owner == owners[o]) {
                    for b in &mut seen[r.start as usize..=r.end as usize] {
                        assert!(b.is_none(), "an owner's ranges overlap");
                        *b = Some(r.exclusive);
                    }
                }
                assert_eq!(&seen, bytes);
            }
        }
    }
}
