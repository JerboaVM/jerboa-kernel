//! The crash test bench: a disk that remembers what it was asked to do and
//! rebuilds every state a power cut could have left behind.
//!
//! A test runs a workload against a [`Recorder`], which behaves as a disk
//! and logs each write, discard and flush. [`explore`] then walks the log.
//! For every instant at which the machine could have died it builds the
//! disks that could exist at that instant under the rules of
//! [`BlockDevice`] and hands each to a checker, which mounts it and decides
//! whether the file system kept its promises:
//!
//! - everything up to the last completed flush is there;
//! - of the writes after it, any subset is there, each possibly torn at
//!   sector boundaries;
//! - a discarded range holds garbage.
//!
//! The workload tells the checker what had been promised by leaving
//! [`Recorder::mark`]s in the log ("the `fsync` of file 3 returned"); a
//! crash state comes with the marks that precede it.
//!
//! The number of subsets grows as two to the number of writes between
//! flushes, so above [`Policy::exhaustive`] pending writes the bench samples
//! them with a seeded generator. A failure names the exact state, and
//! [`Scenario::build`] rebuilds it for a debugger.
//!
//! The bench exists before the file system it is for, as the roadmap
//! requires: the file system is developed against it, not validated by it
//! afterwards.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use std::sync::Mutex;

use super::{BlockDevice, IoError, SECTOR, check_range};

/// What a discarded sector reads as. Not zero on purpose: code that reads a
/// range it discarded and expects zeros must fail here, because a real disk
/// promises nothing.
pub const DISCARDED: u8 = 0xdd;

/// A disk held in memory.
pub struct MemDisk {
    data: Mutex<Vec<u8>>,
    read_only: bool,
}

impl MemDisk {
    /// A disk of `sectors` zeroed sectors.
    pub fn new(sectors: u64) -> Self {
        Self::from_bytes(vec![0; sectors as usize * SECTOR])
    }

    /// A disk with the given contents, whose length must be whole sectors.
    pub fn from_bytes(data: Vec<u8>) -> Self {
        assert!(
            data.len().is_multiple_of(SECTOR),
            "a disk is a whole number of sectors"
        );
        Self {
            data: Mutex::new(data),
            read_only: false,
        }
    }

    /// The same disk, refusing writes.
    pub fn into_read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// A copy of the contents.
    pub fn bytes(&self) -> Vec<u8> {
        self.data.lock().unwrap().clone()
    }
}

impl BlockDevice for MemDisk {
    fn sectors(&self) -> u64 {
        (self.data.lock().unwrap().len() / SECTOR) as u64
    }

    fn read(&self, sector: u64, buf: &mut [u8]) -> Result<(), IoError> {
        let data = self.data.lock().unwrap();
        check_range((data.len() / SECTOR) as u64, sector, buf.len())?;
        let at = sector as usize * SECTOR;
        buf.copy_from_slice(&data[at..at + buf.len()]);
        Ok(())
    }

    fn write(&self, sector: u64, buf: &[u8]) -> Result<(), IoError> {
        if self.read_only {
            return Err(IoError::ReadOnly);
        }
        let mut data = self.data.lock().unwrap();
        check_range((data.len() / SECTOR) as u64, sector, buf.len())?;
        let at = sector as usize * SECTOR;
        data[at..at + buf.len()].copy_from_slice(buf);
        Ok(())
    }

    fn flush(&self) -> Result<(), IoError> {
        Ok(())
    }

    fn discard(&self, sector: u64, count: u64) -> Result<(), IoError> {
        if self.read_only {
            return Err(IoError::ReadOnly);
        }
        let mut data = self.data.lock().unwrap();
        let len = usize::try_from(count)
            .ok()
            .and_then(|c| c.checked_mul(SECTOR))
            .ok_or(IoError::OutOfRange)?;
        check_range((data.len() / SECTOR) as u64, sector, len)?;
        let at = sector as usize * SECTOR;
        data[at..at + len].fill(DISCARDED);
        Ok(())
    }

    fn can_discard(&self) -> bool {
        true
    }

    fn read_only(&self) -> bool {
        self.read_only
    }
}

/// One entry of a recorder's log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Write {
        sector: u64,
        data: Vec<u8>,
    },
    Discard {
        sector: u64,
        count: u64,
    },
    Flush,
    /// A note from the workload: what it had been promised by this point.
    Mark(u64),
}

/// A fault the recorder injects, to test what the storage code does when
/// the disk fails rather than when the power does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The write that would be log entry `at` fails, and so does every
    /// flush after it: the contract says a flush never succeeds over lost
    /// data.
    Write { at: usize },
    /// The flush that would be log entry `at` fails, and so does every
    /// flush after it.
    Flush { at: usize },
    /// The `nth` read (from 0) fails; later reads succeed.
    Read { nth: usize },
}

struct Recording {
    current: Vec<u8>,
    ops: Vec<Op>,
    faults: Vec<Fault>,
    reads: usize,
    /// Set by the first failed write or flush.
    broken: bool,
}

/// A disk that logs what it is asked to do.
pub struct Recorder {
    base: Vec<u8>,
    state: Mutex<Recording>,
}

impl Recorder {
    /// A recorder over a disk of `sectors` zeroed sectors.
    pub fn new(sectors: u64) -> Self {
        Self::from_bytes(vec![0; sectors as usize * SECTOR])
    }

    /// A recorder over a disk with the given contents, taken as durable.
    pub fn from_bytes(base: Vec<u8>) -> Self {
        assert!(
            base.len().is_multiple_of(SECTOR),
            "a disk is a whole number of sectors"
        );
        Self {
            state: Mutex::new(Recording {
                current: base.clone(),
                ops: Vec::new(),
                faults: Vec::new(),
                reads: 0,
                broken: false,
            }),
            base,
        }
    }

    /// Leaves a note in the log. A crash state is given the marks that
    /// precede the crash, so a workload marks a promise right after it was
    /// made: after `fsync` returned, not before calling it.
    pub fn mark(&self, mark: u64) {
        self.state.lock().unwrap().ops.push(Op::Mark(mark));
    }

    /// Arranges for a request to fail.
    pub fn inject(&self, fault: Fault) {
        self.state.lock().unwrap().faults.push(fault);
    }

    /// How many entries the log has: the position the next one will take.
    pub fn position(&self) -> usize {
        self.state.lock().unwrap().ops.len()
    }

    /// The disk as it was before the workload.
    pub fn base(&self) -> &[u8] {
        &self.base
    }

    /// A copy of the log.
    pub fn ops(&self) -> Vec<Op> {
        self.state.lock().unwrap().ops.clone()
    }

    /// The disk as the workload sees it now: what a clean shutdown leaves.
    pub fn current(&self) -> MemDisk {
        MemDisk::from_bytes(self.state.lock().unwrap().current.clone())
    }
}

impl BlockDevice for Recorder {
    fn sectors(&self) -> u64 {
        (self.base.len() / SECTOR) as u64
    }

    fn read(&self, sector: u64, buf: &mut [u8]) -> Result<(), IoError> {
        check_range(self.sectors(), sector, buf.len())?;
        let mut state = self.state.lock().unwrap();
        let nth = state.reads;
        state.reads += 1;
        if state.faults.contains(&Fault::Read { nth }) {
            return Err(IoError::Device);
        }
        let at = sector as usize * SECTOR;
        buf.copy_from_slice(&state.current[at..at + buf.len()]);
        Ok(())
    }

    fn write(&self, sector: u64, buf: &[u8]) -> Result<(), IoError> {
        check_range(self.sectors(), sector, buf.len())?;
        let mut state = self.state.lock().unwrap();
        let fault = Fault::Write {
            at: state.ops.len(),
        };
        if state.faults.contains(&fault) {
            // The failed write leaves no entry, so the next one would take
            // the same position: the fault is spent.
            state.faults.retain(|f| *f != fault);
            state.broken = true;
            return Err(IoError::Device);
        }
        let at = sector as usize * SECTOR;
        state.current[at..at + buf.len()].copy_from_slice(buf);
        state.ops.push(Op::Write {
            sector,
            data: buf.to_vec(),
        });
        Ok(())
    }

    fn flush(&self) -> Result<(), IoError> {
        let mut state = self.state.lock().unwrap();
        if state.broken
            || state.faults.contains(&Fault::Flush {
                at: state.ops.len(),
            })
        {
            state.broken = true;
            return Err(IoError::Device);
        }
        state.ops.push(Op::Flush);
        Ok(())
    }

    fn discard(&self, sector: u64, count: u64) -> Result<(), IoError> {
        let len = usize::try_from(count)
            .ok()
            .and_then(|c| c.checked_mul(SECTOR))
            .ok_or(IoError::OutOfRange)?;
        check_range(self.sectors(), sector, len)?;
        let mut state = self.state.lock().unwrap();
        let at = sector as usize * SECTOR;
        state.current[at..at + len].fill(DISCARDED);
        state.ops.push(Op::Discard { sector, count });
        Ok(())
    }

    fn can_discard(&self) -> bool {
        true
    }
}

/// How much of the state space [`explore`] visits.
#[derive(Debug, Clone)]
pub struct Policy {
    /// With at most this many writes pending at a crash point, every subset
    /// of them is tried.
    pub exhaustive: u32,
    /// With more, this many random subsets are tried per crash point, in
    /// addition to "none of them" and "all of them".
    pub samples: u32,
    /// Random torn variants tried per crash point: one of the applied
    /// writes keeps only some of its sectors.
    pub torn: u32,
    /// Seed of the generator that picks the samples.
    pub seed: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            exhaustive: 6,
            samples: 24,
            torn: 4,
            seed: 0x6a65_7262_6f61,
        }
    }
}

/// One pending operation as a crash state has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// Index of the operation in the log.
    pub op: usize,
    /// For a torn write, which of its sectors reached the disk.
    pub sectors: Option<Vec<bool>>,
}

/// One state a crash could have left: enough to rebuild it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scenario {
    /// The machine died after log entries `..point` were issued.
    pub point: usize,
    /// The operations after the last flush that reached the disk.
    pub applied: Vec<Applied>,
}

impl Scenario {
    /// The disk this scenario describes.
    pub fn build(&self, base: &[u8], ops: &[Op]) -> MemDisk {
        let durable = last_flush(ops, self.point).map_or(0, |f| f + 1);
        let mut image = base.to_vec();
        for op in &ops[..durable] {
            apply(&mut image, op, None);
        }
        for applied in &self.applied {
            apply(&mut image, &ops[applied.op], applied.sectors.as_deref());
        }
        MemDisk::from_bytes(image)
    }
}

/// A crash state as the checker receives it.
pub struct Crash<'a> {
    pub scenario: &'a Scenario,
    /// The marks the workload left before the crash, in order.
    pub marks: &'a [u64],
    /// The marks that precede the last completed flush: what was promised
    /// *and* flushed. A file system that makes promises only at flushes
    /// checks these.
    pub flushed_marks: &'a [u64],
}

/// What [`explore`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Instants at which the machine was made to die.
    pub points: usize,
    /// Disks handed to the checker.
    pub states: usize,
    /// Crash points with more pending writes than `Policy::exhaustive`,
    /// whose subsets were sampled rather than enumerated.
    pub sampled_points: usize,
}

/// A crash state the checker rejected.
#[derive(Debug)]
pub struct Failure {
    pub scenario: Scenario,
    pub reason: String,
}

impl core::fmt::Display for Failure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "after a crash at log entry {} with {:?}: {}",
            self.scenario.point, self.scenario.applied, self.reason
        )
    }
}

fn last_flush(ops: &[Op], point: usize) -> Option<usize> {
    ops[..point].iter().rposition(|op| matches!(op, Op::Flush))
}

fn apply(image: &mut [u8], op: &Op, sectors: Option<&[bool]>) {
    match op {
        Op::Write { sector, data } => {
            let at = *sector as usize * SECTOR;
            match sectors {
                None => image[at..at + data.len()].copy_from_slice(data),
                Some(mask) => {
                    for (i, keep) in mask.iter().enumerate() {
                        if *keep {
                            let from = i * SECTOR;
                            image[at + from..at + from + SECTOR]
                                .copy_from_slice(&data[from..from + SECTOR]);
                        }
                    }
                }
            }
        }
        Op::Discard { sector, count } => {
            let at = *sector as usize * SECTOR;
            image[at..at + *count as usize * SECTOR].fill(DISCARDED);
        }
        Op::Flush | Op::Mark(_) => {}
    }
}

/// SplitMix64: small, seedable and good enough to pick samples.
struct Sampler(u64);

impl Sampler {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Hands `check` every disk a crash during the logged workload could have
/// left, within `policy`. Stops at the first one it rejects.
///
/// Crash points are every position of the log, including before the first
/// entry and after the last. A subset of pending writes that does not
/// include the latest one was already a state of an earlier crash point, so
/// it is not repeated unless a mark has changed what is expected since.
pub fn explore(
    base: &[u8],
    ops: &[Op],
    policy: &Policy,
    mut check: impl FnMut(&Crash<'_>, MemDisk) -> Result<(), String>,
) -> Result<Stats, Failure> {
    let mut stats = Stats::default();
    let mut sampler = Sampler(policy.seed);
    // The disk as of the last flush, kept up to date as the walk advances.
    let mut durable = base.to_vec();
    let mut durable_upto = 0;
    let mut marks = Vec::new();
    let mut flushed_marks = 0;
    let mut pending: Vec<usize> = Vec::new();

    for point in 0..=ops.len() {
        // What the entry just before this point changed.
        let mut fresh = point == 0;
        let mut must_include = None;
        if point > 0 {
            match &ops[point - 1] {
                Op::Flush => {
                    for op in &ops[durable_upto..point] {
                        apply(&mut durable, op, None);
                    }
                    durable_upto = point;
                    pending.clear();
                    flushed_marks = marks.len();
                    fresh = true;
                }
                Op::Mark(mark) => {
                    marks.push(*mark);
                    fresh = true;
                }
                Op::Write { .. } | Op::Discard { .. } => {
                    pending.push(point - 1);
                    must_include = Some(point - 1);
                }
            }
        }
        stats.points += 1;

        // The subsets of `pending` to try, as lists of log indices.
        let free: &[usize] = match must_include {
            Some(_) => &pending[..pending.len() - 1],
            None if fresh => &pending,
            None => unreachable!("every entry is a flush, a mark, a write or a discard"),
        };
        let mut subsets: Vec<Vec<usize>> = Vec::new();
        if free.len() as u32 <= policy.exhaustive {
            for bits in 0..1u64 << free.len() {
                subsets.push(
                    free.iter()
                        .enumerate()
                        .filter(|(i, _)| bits >> i & 1 == 1)
                        .map(|(_, op)| *op)
                        .collect(),
                );
            }
        } else {
            stats.sampled_points += 1;
            subsets.push(Vec::new());
            subsets.push(free.to_vec());
            for _ in 0..policy.samples {
                // Vary the density: a file system bug may need almost all
                // or almost none of the writes to show.
                let density = sampler.below(7) + 1;
                subsets.push(
                    free.iter()
                        .copied()
                        .filter(|_| sampler.below(8) < density)
                        .collect(),
                );
            }
        }
        if let Some(last) = must_include {
            for subset in &mut subsets {
                subset.push(last);
            }
        }

        let whole = subsets.len();
        // Torn variants: take some of the subsets again with one of their
        // multi-sector writes cut.
        let mut scenarios: Vec<Scenario> = subsets
            .into_iter()
            .map(|subset| Scenario {
                point,
                applied: subset
                    .into_iter()
                    .map(|op| Applied { op, sectors: None })
                    .collect(),
            })
            .collect();
        for _ in 0..policy.torn {
            let source = &scenarios[sampler.below(whole)];
            let tearable: Vec<usize> = source
                .applied
                .iter()
                .enumerate()
                .filter(
                    |(_, a)| matches!(&ops[a.op], Op::Write { data, .. } if data.len() > SECTOR),
                )
                .map(|(i, _)| i)
                .collect();
            if tearable.is_empty() {
                continue;
            }
            let mut torn = source.clone();
            let victim = tearable[sampler.below(tearable.len())];
            let Op::Write { data, .. } = &ops[torn.applied[victim].op] else {
                unreachable!()
            };
            let count = data.len() / SECTOR;
            let mut mask = vec![false; count];
            // Half the time a prefix, the shape a sequential writer leaves;
            // otherwise any proper, non-empty subset.
            if sampler.below(2) == 0 {
                let cut = 1 + sampler.below(count - 1);
                mask[..cut].fill(true);
            } else {
                for keep in &mut mask {
                    *keep = sampler.below(2) == 0;
                }
                mask[sampler.below(count)] = true;
                let clear = sampler.below(count);
                if mask.iter().all(|k| *k) {
                    mask[clear] = false;
                }
            }
            torn.applied[victim].sectors = Some(mask);
            scenarios.push(torn);
        }

        for scenario in scenarios {
            let mut image = durable.clone();
            for applied in &scenario.applied {
                apply(&mut image, &ops[applied.op], applied.sectors.as_deref());
            }
            stats.states += 1;
            let crash = Crash {
                scenario: &scenario,
                marks: &marks,
                flushed_marks: &marks[..flushed_marks],
            };
            if let Err(reason) = check(&crash, MemDisk::from_bytes(image)) {
                return Err(Failure { scenario, reason });
            }
        }
    }
    Ok(stats)
}

/// Runs [`explore`] over everything a recorder logged.
pub fn explore_recorder(
    recorder: &Recorder,
    policy: &Policy,
    check: impl FnMut(&Crash<'_>, MemDisk) -> Result<(), String>,
) -> Result<Stats, Failure> {
    explore(recorder.base(), &recorder.ops(), policy, check)
}

/// Describes a failure with the log around it, for a test's panic message.
pub fn report(failure: &Failure, ops: &[Op]) -> String {
    let mut out = format!("{failure}\nlog up to the crash:\n");
    let from = last_flush(ops, failure.scenario.point).unwrap_or(0);
    for (i, op) in ops
        .iter()
        .enumerate()
        .take(failure.scenario.point)
        .skip(from)
    {
        let line = match op {
            Op::Write { sector, data } => {
                format!("write {} sectors at {sector}", data.len() / SECTOR)
            }
            Op::Discard { sector, count } => format!("discard {count} sectors at {sector}"),
            Op::Flush => String::from("flush"),
            Op::Mark(mark) => format!("mark {mark}"),
        };
        out.push_str(&format!("  {i:5}  {line}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    //! The bench is tested on two toy stores with one record each: one that
    //! orders its writes correctly, which every crash state must accept,
    //! and three with a classic mistake each, which the bench must catch.
    //! A bench that cannot fail a broken store proves nothing about a
    //! correct one.

    use super::*;

    /// A store of one value with two slots and a pointer sector.
    ///
    /// Sector 0: `[magic, slot, checksum]`. Slots: sectors 8.. and 16..,
    /// each `LEN` sectors. `put` writes the unused slot, flushes, points
    /// sector 0 at it and flushes again.
    const LEN: usize = 4;
    const MAGIC: u8 = 0x4a;

    #[derive(Clone, Copy, PartialEq)]
    enum Bug {
        None,
        /// The pointer is written before the data is flushed.
        NoBarrier,
        /// The value is overwritten in place.
        InPlace,
        /// `put` returns before the pointer is flushed.
        NoFinalFlush,
    }

    fn slot_sector(slot: u8) -> u64 {
        8 + u64::from(slot) * 8
    }

    fn value(seed: u8) -> Vec<u8> {
        (0..LEN * SECTOR)
            .map(|i| seed.wrapping_add((i / SECTOR) as u8))
            .collect()
    }

    /// FNV-1a.
    fn checksum(data: &[u8]) -> [u8; 8] {
        data.iter()
            .fold(0xcbf2_9ce4_8422_2325u64, |sum, b| {
                (sum ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
            })
            .to_le_bytes()
    }

    fn get(disk: &dyn BlockDevice) -> Result<Option<Vec<u8>>, String> {
        let mut head = [0u8; SECTOR];
        disk.read(0, &mut head).map_err(|e| format!("{e:?}"))?;
        if head[0] != MAGIC {
            return Ok(None);
        }
        let mut data = vec![0; LEN * SECTOR];
        disk.read(slot_sector(head[1]), &mut data)
            .map_err(|e| format!("{e:?}"))?;
        if checksum(&data) != head[2..10] {
            return Err(String::from("the value does not match its checksum"));
        }
        Ok(Some(data))
    }

    fn put(disk: &dyn BlockDevice, data: &[u8], bug: Bug) -> Result<(), IoError> {
        let mut head = [0u8; SECTOR];
        disk.read(0, &mut head)?;
        let current = if head[0] == MAGIC { head[1] } else { 1 };
        let slot = if bug == Bug::InPlace {
            current
        } else {
            1 - current
        };
        disk.write(slot_sector(slot), data)?;
        if bug != Bug::NoBarrier {
            disk.flush()?;
        }
        head[0] = MAGIC;
        head[1] = slot;
        head[2..10].copy_from_slice(&checksum(data));
        disk.write(0, &head)?;
        if bug != Bug::NoFinalFlush {
            disk.flush()?;
        }
        Ok(())
    }

    /// Stores values 1, 2, 3 and marks each once `put` has returned.
    fn run(bug: Bug) -> Result<Stats, Failure> {
        let recorder = Recorder::new(64);
        for seed in 1..=3u8 {
            put(&recorder, &value(seed), bug).unwrap();
            recorder.mark(u64::from(seed));
        }
        explore_recorder(&recorder, &Policy::default(), |crash, disk| {
            let found = get(&disk)?;
            // The last value whose `put` returned must be there, or the
            // one being stored when the machine died.
            let promised = crash.marks.last().copied().unwrap_or(0) as u8;
            let accept = [promised, promised + 1];
            match found {
                None if promised == 0 => Ok(()),
                None => Err(format!("value {promised} was stored and nothing is there")),
                Some(data) => match accept
                    .iter()
                    .find(|seed| **seed != 0 && data == value(**seed))
                {
                    Some(_) => Ok(()),
                    None => Err(format!(
                        "found value {}, expected {promised} or the next",
                        data[0]
                    )),
                },
            }
        })
    }

    #[test]
    fn a_correct_store_survives_every_crash() {
        let stats = run(Bug::None).unwrap_or_else(|failure| panic!("{failure}"));
        // Before anything, and after each of 3 × (write, flush, write,
        // flush, mark).
        assert_eq!(stats.points, 16);
        assert!(
            stats.states > stats.points,
            "torn variants are tried: {stats:?}"
        );
    }

    #[test]
    fn a_missing_barrier_is_caught() {
        let failure = run(Bug::NoBarrier).expect_err("the pointer can land without its data");
        assert!(failure.reason.contains("checksum"), "{failure}");
    }

    #[test]
    fn an_overwrite_in_place_is_caught() {
        let failure =
            run(Bug::InPlace).expect_err("an interrupted overwrite destroys the old value");
        assert!(failure.reason.contains("checksum"), "{failure}");
    }

    #[test]
    fn a_promise_made_before_the_flush_is_caught() {
        let failure =
            run(Bug::NoFinalFlush).expect_err("the value is promised while still in the cache");
        assert!(
            failure.reason.contains("expected") || failure.reason.contains("nothing is there"),
            "{failure}"
        );
    }

    #[test]
    fn a_failure_can_be_rebuilt() {
        let recorder = Recorder::new(64);
        for seed in 1..=3u8 {
            put(&recorder, &value(seed), Bug::NoBarrier).unwrap();
        }
        let ops = recorder.ops();
        let failure = explore(recorder.base(), &ops, &Policy::default(), |_, disk| {
            get(&disk).map(|_| ())
        })
        .unwrap_err();
        let disk = failure.scenario.build(recorder.base(), &ops);
        assert!(
            get(&disk).is_err(),
            "the rebuilt disk shows the same damage"
        );
        assert!(report(&failure, &ops).contains("write"));
    }

    #[test]
    fn many_pending_writes_are_sampled_not_enumerated() {
        let recorder = Recorder::new(256);
        for sector in 0..40 {
            recorder.write(sector, &[1; SECTOR]).unwrap();
        }
        recorder.flush().unwrap();
        let policy = Policy {
            exhaustive: 4,
            samples: 8,
            torn: 0,
            seed: 1,
        };
        let stats = explore_recorder(&recorder, &policy, |_, _| Ok(())).unwrap();
        assert_eq!(stats.points, 42);
        assert_eq!(stats.sampled_points, 35);
        assert!(stats.states < 42 * 16, "the walk stays bounded: {stats:?}");
        // The same seed gives the same walk.
        assert_eq!(
            explore_recorder(&recorder, &policy, |_, _| Ok(())).unwrap(),
            stats
        );
    }

    #[test]
    fn what_was_flushed_is_in_every_state() {
        let recorder = Recorder::new(16);
        recorder.write(3, &[7; SECTOR]).unwrap();
        recorder.flush().unwrap();
        recorder.mark(1);
        recorder.write(4, &[8; SECTOR]).unwrap();
        recorder.write(3, &[9; SECTOR]).unwrap();
        let mut saw_old = false;
        let mut saw_new = false;
        explore_recorder(&recorder, &Policy::default(), |crash, disk| {
            let mut sector = [0u8; SECTOR];
            disk.read(3, &mut sector).unwrap();
            if crash.marks.contains(&1) {
                assert!(
                    sector[0] == 7 || sector[0] == 9,
                    "sector 3 holds {}",
                    sector[0]
                );
                saw_old |= sector[0] == 7;
                saw_new |= sector[0] == 9;
            }
            Ok(())
        })
        .unwrap();
        assert!(
            saw_old && saw_new,
            "both outcomes of an unflushed overwrite are explored"
        );
    }

    #[test]
    fn a_discarded_range_reads_as_garbage() {
        let recorder = Recorder::new(16);
        recorder.write(2, &[5; 2 * SECTOR]).unwrap();
        recorder.flush().unwrap();
        recorder.discard(2, 2).unwrap();
        let mut sector = [0u8; SECTOR];
        recorder.read(2, &mut sector).unwrap();
        assert_eq!(sector, [DISCARDED; SECTOR]);
        let mut outcomes = Vec::new();
        let whole = Policy {
            torn: 0,
            ..Policy::default()
        };
        explore_recorder(&recorder, &whole, |_, disk| {
            let mut sector = [0u8; SECTOR];
            disk.read(3, &mut sector).unwrap();
            outcomes.push(sector[0]);
            Ok(())
        })
        .unwrap();
        // Empty, written, written and flushed, discarded.
        assert_eq!(outcomes, [0, 5, 5, DISCARDED]);
    }

    #[test]
    fn injected_faults_fail_the_request_and_every_later_flush() {
        let recorder = Recorder::new(16);
        recorder.inject(Fault::Write { at: 1 });
        recorder.inject(Fault::Read { nth: 0 });
        let mut sector = [0u8; SECTOR];
        assert_eq!(recorder.read(0, &mut sector), Err(IoError::Device));
        assert_eq!(recorder.read(0, &mut sector), Ok(()));
        assert_eq!(recorder.write(0, &sector), Ok(()));
        assert_eq!(recorder.write(1, &sector), Err(IoError::Device));
        assert_eq!(
            recorder.write(1, &sector),
            Ok(()),
            "a later write is accepted"
        );
        assert_eq!(
            recorder.flush(),
            Err(IoError::Device),
            "but nothing can be made durable"
        );
        assert_eq!(recorder.flush(), Err(IoError::Device));
        assert!(!recorder.ops().contains(&Op::Flush));
    }

    #[test]
    fn requests_outside_the_disk_are_refused() {
        let disk = MemDisk::new(8);
        let mut two = [0u8; 2 * SECTOR];
        assert_eq!(disk.read(7, &mut two), Err(IoError::OutOfRange));
        assert_eq!(disk.write(u64::MAX, &two), Err(IoError::OutOfRange));
        assert_eq!(disk.read(0, &mut two[..100]), Err(IoError::OutOfRange));
        assert_eq!(disk.discard(4, u64::MAX), Err(IoError::OutOfRange));
        let recorder = Recorder::new(8);
        assert_eq!(recorder.write(8, &two), Err(IoError::OutOfRange));
        assert_eq!(recorder.discard(7, 2), Err(IoError::OutOfRange));
        assert_eq!(
            MemDisk::new(8).into_read_only().write(0, &two),
            Err(IoError::ReadOnly)
        );
    }
}
