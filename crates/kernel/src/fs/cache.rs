//! The page cache: the contents of files, in memory.
//!
//! A read finds the pages of a file here and goes to the disk only for
//! the ones that are missing, several at a time. A write changes pages
//! here and returns; the disk is written later, by the flusher thread or
//! by `fsync`, many pages per request and straight from the frames.
//!
//! What a crash may leave is decided by the file system, not here: the
//! order is always the one `jk_core::burrow` tests on its crash bench.
//! Blocks are placed when the application writes (a full disk is an error
//! of `write`), the data is written in place, and one transaction then
//! makes it part of the file (`Fs::written`).
//!
//! Locks: a file's cache, then the file system. Nothing that holds the
//! file system's lock takes a cache; what such code needs of a file in
//! use (its size, the time of its last write) is kept in atomics.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::block::{IoError, SECTOR};
use jk_core::burrow::format::BLOCK;
use jk_core::burrow::{FILE_MAX, Fs, FsError, Run};
use jk_core::readahead::Window;
use jk_core::runset::RunSet;
use jk_hal::addr::{PAGE_SIZE, PhysAddr};
use jk_hal::sync::{Once, SpinLock};

use super::disk::{Volume, errno};
use crate::dev::blk::{Disk, PIECES_MAX};
use crate::mm::AddressSpace;
use crate::mm::frames::{self, Frame};
use crate::sched::wait::WaitQueue;
use crate::sync::Mutex;
use crate::uaccess::UserIo;
use crate::{klog, report, sched, time};

const PAGE: u64 = PAGE_SIZE as u64;
// A page of the cache is a block of the file system.
const _: () = assert!(PAGE_SIZE == BLOCK);
const SECTORS: u64 = (PAGE_SIZE / SECTOR) as u64;

/// Pages read at once when one is missing: by a mapping always, by a
/// read that goes on from the last one at first, doubling up to
/// [`READ_MAX`] while it goes on in order.
const READ_AHEAD: u32 = 32;
/// Pages one read from the disk may bring.
const READ_MAX: u32 = 256;
/// Pages a write places and fills per step.
const WRITE_STEP: usize = 256;
/// Dirty pages written back per batch; a file's cache is locked for one
/// batch at a time.
const BATCH: usize = 512;
/// Pages one request to the device carries at most.
const REQUEST_PAGES: usize = 256;
/// Requests in flight at a time for one transfer.
const DEPTH: usize = 8;
/// How often the flusher looks around.
const TICK_NS: u64 = 1_000_000_000;
/// How long a change stays only in memory, at most, without `fsync`.
const COMMIT_INTERVAL_NS: u64 = 5_000_000_000;

/// Frames the cache holds.
static PAGES: AtomicUsize = AtomicUsize::new(0);
/// Of them, the ones with data the disk does not have.
static DIRTY: AtomicUsize = AtomicUsize::new(0);
/// Pages read from the disk, written to it, and given back to make
/// room, since boot.
static READ: AtomicUsize = AtomicUsize::new(0);
static WRITTEN: AtomicUsize = AtomicUsize::new(0);
static EVICTED: AtomicUsize = AtomicUsize::new(0);
/// Orders the files by last use.
static CLOCK: AtomicU64 = AtomicU64::new(1);
/// Where the flusher sleeps.
static WORK: WaitQueue = WaitQueue::new();
static KICKED: AtomicBool = AtomicBool::new(false);
/// Where writers wait while there are too many dirty pages.
static ROOM: WaitQueue = WaitQueue::new();
/// Whether a flusher thread runs.
static FLUSHER: AtomicBool = AtomicBool::new(false);
/// A page of zeros: what a hole reads as.
static ZERO: Once<Frame> = Once::new();

/// Dirty pages above which writers wait for the flusher.
fn dirty_limit() -> usize {
    (frames::usage().0 / 8).clamp(256, 16384)
}

/// Whether the cache should give memory back: less than an eighth of
/// memory is free. Until then the cache keeps what it has read, however
/// much of memory that is: nobody else has asked for it, and a file
/// larger than half of memory that is read all over would otherwise be
/// read from the disk again and again. A program that then asks for
/// more than is free gets it from here ([`reclaim`]).
fn crowded() -> bool {
    let (total, used) = frames::usage();
    PAGES.load(Ordering::Relaxed) != 0 && total.saturating_sub(used) < total / 8
}

/// Whether memory itself is short, whoever holds it: the moment to give
/// pages back at once and not when the flusher next runs.
fn short() -> bool {
    let (total, used) = frames::usage();
    total.saturating_sub(used) < total / 16
}

fn kick() {
    KICKED.store(true, Ordering::Release);
    WORK.wake_all();
}

/// What the cache holds and has done, for the log.
pub struct Usage {
    pub pages: usize,
    pub dirty: usize,
    pub read: usize,
    pub written: usize,
    pub evicted: usize,
}

pub fn usage() -> Usage {
    Usage {
        pages: PAGES.load(Ordering::Relaxed),
        dirty: DIRTY.load(Ordering::Relaxed),
        read: READ.load(Ordering::Relaxed),
        written: WRITTEN.load(Ordering::Relaxed),
        evicted: EVICTED.load(Ordering::Relaxed),
    }
}

struct Page {
    frame: Frame,
    /// The device block the page is read from and written to.
    at: u64,
    dirty: bool,
    /// A write-back is carrying the page to the disk without the cache
    /// locked. It stays where it is until that ends: read again from the
    /// disk it could be older than itself.
    writing: bool,
}

/// What the kernel knows of a file beyond what is on disk. It outlives
/// the file's last user, so that a file opened again finds its pages.
pub struct Shared {
    pub ino: u32,
    /// The file lost its last name while in use.
    pub removed: AtomicBool,
    /// The directory and the name the file was last opened by, for the
    /// watches of that directory. A rename changes it.
    place: SpinLock<Option<(u32, Vec<u8>)>>,
    /// The file is the program that is running, whose pages are the
    /// program's memory: it is not to be written to.
    pub text: AtomicBool,
    /// The address spaces that have mapped the file: where a page that
    /// is written back, or cut off, may be in a page table.
    mappers: SpinLock<Vec<Weak<AddressSpace>>>,
    /// The size as applications see it; `u64::MAX` until it is known.
    size: AtomicU64,
    /// The time of the last write the disk does not know of; 0 if none.
    mtime: AtomicU64,
    /// Something here is for the flusher to write.
    wants: AtomicBool,
    used: AtomicU64,
    /// A write-back of the file is between taking its batch and recording
    /// it, with the cache unlocked. Changes under the cache's lock.
    writing: AtomicBool,
    /// Woken when `writing` clears.
    settled: WaitQueue,
    cache: Mutex<Cache>,
}

struct Cache {
    /// Whether `size` and `on_disk` have been read from the inode.
    known: bool,
    /// The size of the file as applications see it.
    size: u64,
    /// The size in the inode: never more than `size`.
    on_disk: u64,
    pages: BTreeMap<u32, Page>,
    /// Blocks reserved for dirty pages and not part of the file yet.
    runs: Vec<Run>,
    /// The pages that hold something the disk does not, by index: what
    /// a write-back takes, without looking at the others.
    dirty: RunSet,
    /// The size or the time changed and the inode does not know.
    meta: bool,
    /// Why data that `write` accepted did not reach the disk: what the
    /// next `fsync` reports.
    error: Option<Errno>,
    /// How far `read` reads ahead.
    ahead: Window,
}

impl Shared {
    pub fn new(ino: u32) -> Self {
        Self {
            ino,
            removed: AtomicBool::new(false),
            place: SpinLock::new(None),
            text: AtomicBool::new(false),
            mappers: SpinLock::new(Vec::new()),
            size: AtomicU64::new(u64::MAX),
            mtime: AtomicU64::new(0),
            wants: AtomicBool::new(false),
            used: AtomicU64::new(0),
            writing: AtomicBool::new(false),
            settled: WaitQueue::new(),
            cache: Mutex::new(Cache {
                known: false,
                size: 0,
                on_disk: 0,
                pages: BTreeMap::new(),
                runs: Vec::new(),
                dirty: RunSet::new(),
                meta: false,
                error: None,
                ahead: Window::default(),
            }),
        }
    }

    /// The file's size, if it differs or may differ from the inode's.
    /// Notes that the file is `name` in the directory `parent`.
    pub fn set_place(&self, parent: u32, name: &[u8]) {
        let place = (!name.is_empty()).then(|| (parent, name.to_vec()));
        let old = core::mem::replace(&mut *self.place.lock(), place);
        drop(old);
    }

    /// The directory the file is in and its name there, if known.
    pub fn place(&self) -> Option<(u32, Vec<u8>)> {
        self.place.lock().clone()
    }

    /// Notes that `space` maps the file.
    pub fn add_mapper(&self, space: &Arc<AddressSpace>) {
        let mut mappers = self.mappers.lock();
        mappers.retain(|known| known.strong_count() > 0);
        if !mappers
            .iter()
            .any(|known| known.as_ptr() == Arc::as_ptr(space))
        {
            mappers.push(Arc::downgrade(space));
        }
    }

    /// The address spaces that map the file and still exist.
    fn mappers(&self) -> Vec<Arc<AddressSpace>> {
        self.mappers
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }

    pub fn size_hint(&self) -> Option<u64> {
        Some(self.size.load(Ordering::Acquire)).filter(|size| *size != u64::MAX)
    }

    /// The time of a write the inode does not have yet.
    pub fn mtime_hint(&self) -> Option<u64> {
        Some(self.mtime.load(Ordering::Acquire)).filter(|time| *time != 0)
    }

    /// The application set the file's time: that is the time of its
    /// last write from now on, whatever the cache still has to write.
    pub fn set_mtime(&self, time: u64) {
        self.mtime.store(time, Ordering::Release);
    }
}

/// Reads or writes whole pages, each a device block and a frame, in
/// order of block. The frames are the device's until this returns, and
/// for good if it fails and the disk is broken.
fn transfer(disk: &Disk, write: bool, pages: &[(u64, PhysAddr)]) -> Result<(), IoError> {
    let max = disk.pieces_max().min(PIECES_MAX);
    let mut tickets = VecDeque::new();
    let mut failed = None;
    let mut i = 0;
    while i < pages.len() && failed.is_none() {
        // One request: blocks that follow each other on the device, in
        // as few pieces as the frames allow.
        let mut pieces = [(0u64, 0u32); PIECES_MAX];
        let mut count = 0;
        let start = pages[i].0;
        let mut j = i;
        while j < pages.len() && j - i < REQUEST_PAGES && pages[j].0 == start + (j - i) as u64 {
            let frame = pages[j].1.0;
            if count > 0 && pieces[count - 1].0 + u64::from(pieces[count - 1].1) == frame {
                pieces[count - 1].1 += PAGE_SIZE as u32;
            } else if count < max {
                pieces[count] = (frame, PAGE_SIZE as u32);
                count += 1;
            } else {
                break;
            }
            j += 1;
        }
        // A request waited for gives its slot back: without that the
        // device's queue would fill with finished requests.
        if tickets.len() == DEPTH
            && let Some(Err(e)) = tickets.pop_front().map(|t| disk.finish(t))
        {
            failed = Some(e);
            break;
        }
        loop {
            match disk.begin(write, start * SECTORS, &pieces[..count]) {
                Ok(Some(ticket)) => {
                    tickets.push_back(ticket);
                    break;
                }
                // No room in the queue. Some of it may be held by the
                // requests made here, so one of them is finished before
                // waiting: a thread that waited for room with requests of
                // its own uncollected could wait for itself.
                Ok(None) => match tickets.pop_front() {
                    Some(ticket) => {
                        if let Err(e) = disk.finish(ticket) {
                            failed = Some(e);
                            break;
                        }
                    }
                    None => disk.wait_for_room(count),
                },
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        i = j;
    }
    for ticket in tickets {
        if let Err(e) = disk.finish(ticket) {
            failed.get_or_insert(e);
        }
    }
    failed.map_or(Ok(()), Err)
}

/// What [`Cache::prepare`] did for a write, to undo if the data does
/// not come.
struct Prepared {
    /// Runs reserved by this step.
    runs: Vec<Run>,
    /// Pages this step created.
    fresh: Vec<u32>,
    /// Of them, the ones over data of the file that was not read,
    /// because the write was to replace all of it: until it has, they
    /// do not hold what the file does.
    blind: Vec<u32>,
}

impl Cache {
    fn load(&mut self, vol: &Volume, shared: &Shared) -> Result<(), Errno> {
        if !self.known {
            let inode = vol.fs.lock().getattr(shared.ino).map_err(errno)?;
            self.size = inode.size;
            self.on_disk = inode.size;
            self.known = true;
            shared.size.store(inode.size, Ordering::Release);
        }
        shared
            .used
            .store(CLOCK.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
        Ok(())
    }

    fn mark(&mut self, shared: &Shared, index: u32) {
        if let Some(page) = self.pages.get_mut(&index) {
            if !page.dirty {
                page.dirty = true;
                self.dirty.insert(index);
                DIRTY.fetch_add(1, Ordering::Relaxed);
            }
            shared.wants.store(true, Ordering::Release);
        }
    }

    fn set_size(&mut self, shared: &Shared, size: u64) {
        self.size = size;
        shared.size.store(size, Ordering::Release);
    }

    /// Notes a change the inode has to learn of.
    fn stamp(&mut self, shared: &Shared) {
        self.meta = true;
        shared.mtime.store(time::realtime_ns(), Ordering::Release);
        shared.wants.store(true, Ordering::Release);
    }

    /// Lets go of every page from `keep` on, written or not, and of the
    /// blocks reserved for them.
    fn drop_from(&mut self, vol: &Volume, keep: u32) {
        let gone = self.pages.split_off(&keep);
        let dirty = self.dirty.truncate_from(keep);
        DIRTY.fetch_sub(dirty, Ordering::Relaxed);
        PAGES.fetch_sub(gone.len(), Ordering::Relaxed);
        if self.runs.iter().any(|run| run.block + run.len > keep) {
            vol.fs.lock().unplace_from(&mut self.runs, keep);
        }
    }

    /// Frees up to `count` pages the disk has a copy of, lowest first,
    /// outside `spare`. Returns how many.
    fn evict(&mut self, spare: Range<u32>, count: usize) -> usize {
        let victims: Vec<u32> = self
            .pages
            .iter()
            // A page an application has mapped frees nothing by going,
            // and the mapping would stop seeing what is written here.
            .filter(|(index, page)| {
                !page.dirty && !page.writing && !spare.contains(index) && page.frame.refs() == 1
            })
            .map(|(index, _)| *index)
            .take(count)
            .collect();
        for index in &victims {
            self.pages.remove(index);
        }
        PAGES.fetch_sub(victims.len(), Ordering::Relaxed);
        EVICTED.fetch_add(victims.len(), Ordering::Relaxed);
        victims.len()
    }

    /// Makes room for `count` new pages if memory is short.
    ///
    /// The pages of this file are the last to go: it is the one in use.
    /// While there is memory, the flusher is told and takes them from
    /// the files used longest ago; only when there is none left to wait
    /// with does this file give up its own.
    fn make_room(&mut self, spare: Range<u32>, count: usize) {
        if short() {
            self.evict(spare, count + 64);
            kick();
        } else if crowded() {
            kick();
        }
    }

    /// Brings page `index` from the disk, and up to `want` pages with it.
    /// `None` if the file has no block there: the page reads as zeros.
    fn fill(
        &mut self,
        vol: &Volume,
        shared: &Shared,
        index: u32,
        want: u32,
    ) -> Result<Option<PhysAddr>, Errno> {
        // What is past the size on disk is not on disk.
        let stored = self.on_disk.div_ceil(PAGE) as u32;
        if index >= stored {
            return Ok(None);
        }
        let mut count = want.clamp(1, READ_MAX).min(stored - index);
        if let Some((next, _)) = self.pages.range(index + 1..index + count).next() {
            count = next - index;
        }
        let runs = vol
            .fs
            .lock()
            .locate(shared.ino, index, count)
            .map_err(errno)?;
        let Some(run) = runs.first().filter(|run| run.block == index) else {
            return Ok(None);
        };
        self.make_room(index..index + run.len, run.len as usize);
        let mut got: Vec<(u64, Frame)> = Vec::new();
        for i in 0..run.len {
            // The disk writes each of them whole, or the read fails and
            // none is kept.
            match Frame::alloc_stale() {
                Some(frame) => got.push((run.physical + u64::from(i), frame)),
                None => break,
            }
        }
        if got.is_empty() {
            return Err(Errno::ENOMEM);
        }
        let list: Vec<(u64, PhysAddr)> = got.iter().map(|(at, f)| (*at, f.addr())).collect();
        if let Err(e) = transfer(&vol.disk, false, &list) {
            abandon(&vol.disk, got.into_iter().map(|(_, frame)| frame));
            klog!("disk: reading inode {}: {e:?}", shared.ino);
            return Err(Errno::EIO);
        }
        vol.overlay(&list);
        let first = list[0].1;
        PAGES.fetch_add(got.len(), Ordering::Relaxed);
        READ.fetch_add(got.len(), Ordering::Relaxed);
        for (i, (at, frame)) in got.into_iter().enumerate() {
            let page = index + i as u32;
            self.clear_past_end(page, frame.addr());
            self.pages.insert(
                page,
                Page {
                    frame,
                    at,
                    dirty: false,
                    writing: false,
                },
            );
        }
        Ok(Some(first))
    }

    /// Zeros what a page read from disk holds past the end of the file
    /// on disk: an earlier, longer life of the file may have left bytes
    /// there, and the file must never show them.
    fn clear_past_end(&self, page: u32, frame: PhysAddr) {
        let start = u64::from(page) * PAGE;
        if self.on_disk > start && self.on_disk < start + PAGE {
            let used = (self.on_disk - start) as usize;
            jk_hal::frame::zero_range(frame, used, PAGE_SIZE - used);
        }
    }

    /// Before the file grows past `index`, the page it ended in: if the
    /// file has a block there, the page is written back whole, so that
    /// the disk holds zeros after the old end and not what was there.
    fn settle_end(&mut self, vol: &Volume, shared: &Shared, index: u32) -> Result<(), Errno> {
        if !self.pages.contains_key(&index) && self.fill(vol, shared, index, 1)?.is_none() {
            return Ok(());
        }
        self.mark(shared, index);
        Ok(())
    }

    /// Makes every page from `first` to `last` present and placed, for a
    /// write of the bytes from `pos` to `end`. The pages it creates are
    /// dirty at once: their blocks may be reserved, and a reserved block
    /// without its page would be mapped with whatever the disk holds.
    fn prepare(
        &mut self,
        vol: &Volume,
        shared: &Shared,
        first: u32,
        last: u32,
        pos: u64,
        end: u64,
    ) -> Result<Prepared, Errno> {
        self.make_room(first..last + 1, (last - first + 1) as usize);
        let mut placed: Vec<Run> = Vec::new();
        let mut fresh: Vec<(u32, u64, Frame)> = Vec::new();
        let mut reads: Vec<(u64, PhysAddr)> = Vec::new();
        let mut blind: Vec<u32> = Vec::new();
        let gathered = (|| {
            let mut index = first;
            while index <= last {
                if self.pages.contains_key(&index) {
                    index += 1;
                    continue;
                }
                let mut count = 1;
                while index + count <= last && !self.pages.contains_key(&(index + count)) {
                    count += 1;
                }
                // Right after the page before, so the file stays in one
                // piece on the disk.
                let goal = index
                    .checked_sub(1)
                    .and_then(|before| self.pages.get(&before))
                    .map(|page| page.at + 1)
                    .or_else(|| fresh.last().map(|(_, at, _)| at + 1));
                let runs = vol
                    .fs
                    .lock()
                    .place(shared.ino, index, count, goal)
                    .map_err(errno)?;
                placed.extend(runs.iter().copied().filter(|run| run.new));
                for run in runs {
                    for i in 0..run.len {
                        let page = run.block + i;
                        let start = u64::from(page) * PAGE;
                        // A page the write covers only in part keeps the
                        // rest of what the file has there, or zeros. One
                        // it covers whole is not zeroed first: the cache
                        // stays locked until the data is in it, and
                        // `write` drops the page, or zeroes what is left
                        // of it, if the data does not all come.
                        let whole = pos <= start && end >= start + PAGE;
                        let frame = if whole {
                            Frame::alloc_stale()
                        } else {
                            Frame::alloc()
                        }
                        .ok_or(Errno::ENOMEM)?;
                        if !run.new && start < self.on_disk {
                            if whole {
                                blind.push(page);
                            } else {
                                reads.push((run.physical + u64::from(i), frame.addr()));
                            }
                        }
                        fresh.push((page, run.physical + u64::from(i), frame));
                    }
                }
                index += count;
            }
            if !reads.is_empty() {
                transfer(&vol.disk, false, &reads).map_err(|e| {
                    klog!("disk: reading inode {}: {e:?}", shared.ino);
                    Errno::EIO
                })?;
                vol.overlay(&reads);
            }
            Ok(())
        })();
        if let Err(e) = gathered {
            if !placed.is_empty() {
                vol.fs.lock().unplace(&placed);
            }
            if !reads.is_empty() {
                abandon(&vol.disk, fresh.into_iter().map(|(_, _, frame)| frame));
            }
            return Err(e);
        }
        PAGES.fetch_add(fresh.len(), Ordering::Relaxed);
        let mut indices = Vec::with_capacity(fresh.len());
        for (page, at, frame) in fresh {
            self.clear_past_end(page, frame.addr());
            self.pages.insert(
                page,
                Page {
                    frame,
                    at,
                    dirty: false,
                    writing: false,
                },
            );
            self.mark(shared, page);
            indices.push(page);
        }
        Ok(Prepared {
            runs: placed,
            fresh: indices,
            blind,
        })
    }

    /// Takes one batch of dirty pages for a write-back: `None` if there
    /// is nothing to write or to record.
    ///
    /// With `data_only`, a batch that only writes over what the file
    /// already has is not recorded: nothing is needed to read it back,
    /// and the time of the change, which is all a record would hold, is
    /// left for the next write-back. That is `fdatasync`: one write and
    /// one flush, with no transaction in the journal.
    ///
    /// The pages stop being dirty here, so that a write that comes while
    /// they travel makes them dirty again, and are marked as travelling,
    /// so that they stay in memory. The runs leave the cache's list: they
    /// are the batch's to map or to give back.
    fn begin(&mut self, shared: &Shared, data_only: bool) -> Option<Batch> {
        if self.dirty.is_empty() && !self.meta {
            return None;
        }
        // The batch: the lowest dirty pages, up to where no reserved run
        // is cut in two. A run becomes part of the file whole. The dirty
        // pages are found by their own list: a file of a million pages
        // with one to write costs one.
        let mut limit = u32::MAX;
        if let Some(index) = self.dirty.nth(BATCH) {
            limit = index;
            for run in &self.runs {
                if run.block < limit && run.block + run.len > limit {
                    limit = run.block + run.len;
                }
            }
        }
        let indices = self.dirty.take_below(limit);
        let more = !self.dirty.is_empty();
        let time_only = data_only
            && !self.runs.iter().any(|run| run.block < limit)
            && self.size.min(if more {
                u64::from(limit) * PAGE
            } else {
                u64::MAX
            }) <= self.on_disk;
        if time_only && indices.is_empty() {
            // Only the time is owed, and it stays owed.
            return None;
        }
        // A page a program can write to through a mapping stops being
        // so before it stops being dirty: the next write there faults,
        // and the fault marks the page again. What is written while the
        // page travels is then written back another time.
        if !indices.is_empty() {
            for space in shared.mappers() {
                space.protect_file(shared, &indices);
            }
        }
        let mut pages = Vec::with_capacity(indices.len());
        for index in &indices {
            if let Some(page) = self.pages.get_mut(index) {
                page.dirty = false;
                page.writing = true;
                pages.push((*index, page.at, page.frame.clone()));
            }
        }
        DIRTY.fetch_sub(indices.len(), Ordering::Relaxed);
        let (runs, rest) = core::mem::take(&mut self.runs)
            .into_iter()
            .partition(|run| run.block < limit);
        self.runs = rest;
        if time_only {
            // The flusher records the time when it next comes by.
            self.meta = true;
            shared.wants.store(true, Ordering::Release);
        } else if !more {
            // A change made while the batch travels sets it again.
            self.meta = false;
        }
        // Until every dirty page is on the disk the file may not grow
        // past the ones that are.
        let size = if more {
            self.size.min(u64::from(limit) * PAGE)
        } else {
            self.size
        };
        Some(Batch {
            pages,
            runs,
            more,
            size,
            time_only,
            inside: !time_only
                && !self.on_disk.is_multiple_of(PAGE)
                && size > self.on_disk
                && self.on_disk / PAGE == (size - 1) / PAGE,
            mtime: shared.mtime_hint().unwrap_or_else(time::realtime_ns),
        })
    }

    /// Takes a batch back once its pages are on the disk and recorded in
    /// the file, or once that failed.
    fn end(&mut self, vol: &Volume, batch: &Batch, outcome: Result<(), Errno>) {
        for (index, _, _) in &batch.pages {
            if let Some(page) = self.pages.get_mut(index) {
                page.writing = false;
            }
        }
        match outcome {
            Ok(()) => {
                if !batch.time_only {
                    self.on_disk = self.on_disk.max(batch.size);
                }
                WRITTEN.fetch_add(batch.pages.len(), Ordering::Relaxed);
            }
            Err(e) => {
                // The data stays readable while it is in memory, as it
                // would on Linux, and `fsync` says it is not on disk.
                // Pages on blocks that were only reserved go: the blocks
                // are someone else's from now on.
                self.error = Some(e);
                if vol.disk.is_broken() {
                    for (_, _, frame) in &batch.pages {
                        core::mem::forget(frame.clone());
                    }
                }
                let mut gone = 0;
                let mut dirty = 0;
                for run in &batch.runs {
                    for index in run.block..run.block + run.len {
                        gone += usize::from(self.pages.remove(&index).is_some());
                        dirty += usize::from(self.dirty.remove(index));
                    }
                }
                PAGES.fetch_sub(gone, Ordering::Relaxed);
                DIRTY.fetch_sub(dirty, Ordering::Relaxed);
                vol.fs.lock().unplace(&batch.runs);
            }
        }
    }
}

/// What one write-back carries to the disk.
struct Batch {
    /// The pages, by index: where each goes on the device and its frame,
    /// held so that it outlives a page that is dropped meanwhile.
    pages: Vec<(u32, u64, Frame)>,
    /// The reserved runs those pages fill, to map into the file.
    runs: Vec<Run>,
    /// The file has more dirty pages than these.
    more: bool,
    /// The size the file has once the batch is recorded.
    size: u64,
    /// Nothing is recorded: see [`Cache::begin`].
    time_only: bool,
    /// The file grows inside the block it ended in on the disk, so the
    /// transaction can carry the bytes it grows by: see `Fs::written`.
    inside: bool,
    mtime: u64,
}

/// Writes batches of several files to the disk, in one transfer, and
/// records each in its file: many small files that lie next to each other
/// on the disk go in a few requests instead of one each. No cache is
/// locked meanwhile: the files are read and written while the disk works.
/// Returns how each batch ended.
fn carry(vol: &Volume, batches: &[(&Shared, &Batch)]) -> Vec<Result<(), Errno>> {
    let mut list: Vec<(u64, PhysAddr)> = Vec::new();
    let mut outcomes: Vec<Result<(), Errno>> = Vec::with_capacity(batches.len());
    for (shared, batch) in batches {
        let mut settled = Ok(());
        if !batch.pages.is_empty() {
            // The last block of a file that was cut is written in place
            // only once the cut is durable.
            settled = loop {
                let mut fs = vol.fs.lock();
                match fs
                    .settle_cut(shared.ino)
                    .and_then(|()| announce(&mut fs, shared.ino, batch))
                {
                    Err(FsError::Busy) => {
                        drop(fs);
                        sched::yield_now();
                    }
                    settled => break settled.map_err(errno),
                }
            };
        }
        if settled.is_ok() {
            list.extend(batch.pages.iter().map(|(_, at, frame)| (*at, frame.addr())));
        }
        outcomes.push(settled);
    }
    if !list.is_empty() {
        // In order of device block: one request per stretch.
        list.sort_unstable_by_key(|(at, _)| *at);
        if let Err(e) = transfer(&vol.disk, true, &list) {
            // Which pages did not arrive is not known: none is recorded.
            klog!("disk: writing {} pages: {e:?}", list.len());
            for ((_, batch), outcome) in batches.iter().zip(&mut outcomes) {
                if !batch.pages.is_empty() {
                    *outcome = Err(Errno::EIO);
                }
            }
        }
    }
    for ((shared, batch), outcome) in batches.iter().zip(&mut outcomes) {
        if outcome.is_ok() && !batch.time_only {
            // The block the file now ends in, as it was sent. A program
            // that writes to the page meanwhile makes it dirty again,
            // and it is written back again.
            let last = batch
                .inside
                .then(|| {
                    let end = ((batch.size - 1) / PAGE) as u32;
                    batch.pages.iter().find(|(index, _, _)| *index == end)
                })
                .flatten()
                .map(|(_, _, frame)| {
                    let mut copy = vec![0u8; PAGE_SIZE];
                    jk_hal::frame::read(frame.addr(), 0, &mut copy);
                    copy
                });
            *outcome = vol
                .fs
                .lock()
                .written(
                    shared.ino,
                    &batch.runs,
                    batch.size,
                    batch.mtime,
                    last.as_deref(),
                )
                .map_err(errno);
        }
    }
    outcomes
}

/// Tells the file system which of a batch's blocks are about to be
/// written in place, of those it has a copy of in a transaction: it may
/// have to write another transaction first (`Fs::before_write`).
fn announce(fs: &mut Fs, ino: u32, batch: &Batch) -> Result<(), FsError> {
    let copies: Vec<(u64, Vec<u8>)> = batch
        .pages
        .iter()
        .filter(|(_, at, _)| fs.carries(*at))
        .map(|(_, at, frame)| {
            let mut copy = vec![0u8; PAGE_SIZE];
            jk_hal::frame::read(frame.addr(), 0, &mut copy);
            (*at, copy)
        })
        .collect();
    if copies.is_empty() {
        return Ok(());
    }
    fs.before_write(ino, copies.iter().map(|(at, copy)| (*at, &copy[..])))
}

/// Gives a batch back to its file once [`carry`] is done with it.
fn finish(vol: &Volume, shared: &Shared, batch: &Batch, outcome: Result<(), Errno>) {
    {
        let mut cache = shared.cache.lock();
        cache.end(vol, batch, outcome);
        shared.writing.store(false, Ordering::Release);
    }
    shared.settled.wake_all();
}

/// Locks a file's cache once no write-back of the file is under way.
/// For whoever starts one, and for whoever takes pages or reserved
/// blocks away: a truncation, a removal.
fn lock_settled(shared: &Shared) -> crate::sync::MutexGuard<'_, Cache> {
    loop {
        let guard = shared.cache.lock();
        if !shared.writing.load(Ordering::Acquire) {
            return guard;
        }
        drop(guard);
        shared
            .settled
            .wait_until(|| !shared.writing.load(Ordering::Acquire));
    }
}

/// Writes one batch of the file's dirty pages to the disk and records it
/// in the file. Returns whether there was anything to do.
///
/// One at a time per file: two batches under way could carry the same
/// page, and the older copy could reach the disk last.
fn write_back(vol: &Volume, shared: &Shared, data_only: bool) -> bool {
    write_back_for(vol, shared, data_only, false) != Back::Nothing
}

/// How a write-back ended.
#[derive(PartialEq, Eq)]
enum Back {
    /// There was nothing to write.
    Nothing,
    Written,
    /// Written and made durable, with everything the file system had
    /// pending.
    Durable,
}

/// [`write_back`] for a caller that, with `durable`, is going to make
/// the file durable next: the last batch may do so itself.
fn write_back_for(vol: &Volume, shared: &Shared, data_only: bool, durable: bool) -> Back {
    let batch = {
        let mut cache = lock_settled(shared);
        let Some(batch) = cache.begin(shared, data_only) else {
            return Back::Nothing;
        };
        shared.writing.store(true, Ordering::Release);
        batch
    };
    if durable && batch.inside && !batch.more && batch.pages.len() == 1 && batch.runs.is_empty() {
        let outcome = carry_durable(vol, shared, &batch);
        let back = if outcome.is_ok() {
            Back::Durable
        } else {
            Back::Written
        };
        finish(vol, shared, &batch, outcome);
        return back;
    }
    let outcome = carry(vol, &[(shared, &batch)]).pop().unwrap_or(Ok(()));
    finish(vol, shared, &batch, outcome);
    Back::Written
}

/// Writes one page that makes its file longer inside a block the file
/// has, and makes that durable: what a program does when it appends a
/// record to a log and calls `fsync`. The page and the journal travel
/// at the same time, since the transaction carries the bytes added and
/// neither has to be there before the other, and one flush covers both.
fn carry_durable(vol: &Volume, shared: &Shared, batch: &Batch) -> Result<(), Errno> {
    let (_, at, frame) = &batch.pages[0];
    loop {
        let mut fs = vol.fs.lock();
        match fs
            .settle_cut(shared.ino)
            .and_then(|()| announce(&mut fs, shared.ino, batch))
        {
            Err(FsError::Busy) => {
                drop(fs);
                sched::yield_now();
            }
            settled => break settled.map_err(errno)?,
        }
    }
    let mut copy = vec![0u8; PAGE_SIZE];
    jk_hal::frame::read(frame.addr(), 0, &mut copy);
    let pieces = [(frame.addr().0, PAGE_SIZE as u32)];
    let mut ticket = loop {
        match vol.disk.begin(true, at * SECTORS, &pieces) {
            Ok(Some(ticket)) => break Some(ticket),
            Ok(None) => vol.disk.wait_for_room(1),
            Err(e) => {
                klog!("disk: writing a page: {e:?}");
                return Err(Errno::EIO);
            }
        }
    };
    let result = {
        let mut fs = vol.fs.lock();
        let mut settle = || {
            ticket
                .take()
                .map_or(Ok(()), |ticket| vol.disk.finish(ticket))
        };
        fs.written(shared.ino, &[], batch.size, batch.mtime, Some(&copy))
            .and_then(|()| fs.sync_with(&mut settle))
            .map_err(errno)
    };
    // A request is always waited for: the frame is the device's until
    // then.
    match ticket.take().map(|ticket| vol.disk.finish(ticket)) {
        Some(Err(e)) => {
            klog!("disk: writing a page: {e:?}");
            Err(Errno::EIO)
        }
        _ => result,
    }
}

/// Writes back everything the file has to write.
fn flush_file(vol: &Volume, shared: &Shared, data_only: bool) {
    while write_back(vol, shared, data_only) {}
}

/// Frames a failed transfer leaves: freed, unless the device was given
/// up on and may still write to them.
fn abandon(disk: &Disk, frames: impl Iterator<Item = Frame>) {
    if disk.is_broken() {
        frames.for_each(core::mem::forget);
    }
}

/// Reads up to `len` bytes of the file from `offset`: `sink` is given a
/// frame, an offset in it and a length for each piece, in order. Returns
/// the bytes read, fewer than asked at the end of the file.
pub fn read(
    vol: &Volume,
    shared: &Shared,
    mut offset: u64,
    mut len: usize,
    mut sink: impl FnMut(PhysAddr, usize, usize) -> Result<(), Errno>,
) -> Result<usize, Errno> {
    let mut guard = shared.cache.lock();
    let cache = &mut *guard;
    cache.load(vol, shared)?;
    let mut done = 0;
    while len > 0 && offset < cache.size {
        let index = (offset / PAGE) as u32;
        let within = (offset % PAGE) as usize;
        let n = len
            .min(PAGE_SIZE - within)
            .min((cache.size - offset).min(usize::MAX as u64) as usize);
        let found = match cache.pages.get(&index) {
            Some(page) => Ok(Some(page.frame.addr())),
            None => {
                let want = (within + len).div_ceil(PAGE_SIZE).min(READ_MAX as usize) as u32;
                let count = cache.ahead.advance(index, want, READ_AHEAD, READ_MAX);
                cache.fill(vol, shared, index, count)
            }
        };
        let moved = found.and_then(|frame| {
            let frame = frame
                .or_else(|| ZERO.get().map(Frame::addr))
                .ok_or(Errno::ENOMEM)?;
            sink(frame, within, n)
        });
        match moved {
            Ok(()) => {}
            // What was read before the error is the call's result.
            Err(e) if done == 0 => return Err(e),
            Err(_) => break,
        }
        offset += n as u64;
        len -= n;
        done += n;
    }
    Ok(done)
}

/// What a mapping wants a page of its file for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Want {
    /// A private mapping: the page as the file has it now.
    Private,
    /// A shared mapping, to read: the page the file keeps, so that what
    /// is written to the file later shows.
    Shared,
    /// A shared mapping, to write: the page is about to change.
    Write,
}

/// What a mapping of a file finds at one of the file's pages.
pub enum Mapped {
    /// The frame the cache keeps the page in, for the mapping to share.
    Frame(Frame),
    /// Inside the file, with nothing stored: zeros.
    Hole,
    /// The file ends before the page.
    PastEnd,
}

/// The page at `offset`, a multiple of the page size, for a mapping of
/// the file.
///
/// For [`Want::Write`] the page is made dirty, with a block of the disk
/// to go to, before the program can write to it: a write through a
/// mapping cannot fail, so the disk being full is found out here. It
/// stays dirty until a write-back takes the program's right to write
/// away again ([`Cache::begin`]).
pub fn frame(vol: &Volume, shared: &Shared, offset: u64, want: Want) -> Result<Mapped, Errno> {
    let mut guard = shared.cache.lock();
    let cache = &mut *guard;
    cache.load(vol, shared)?;
    if offset >= cache.size {
        return Ok(Mapped::PastEnd);
    }
    let index = (offset / PAGE) as u32;
    let mut found = match cache.pages.get(&index) {
        Some(page) => Some(page.frame.addr()),
        None => cache.fill(vol, shared, index, READ_AHEAD)?,
    };
    if found.is_none() && want != Want::Private {
        // A hole. A shared mapping needs the page the file will keep:
        // one page of it is written, as `write` would, reading nothing.
        match cache.prepare(vol, shared, index, index, offset, offset + 1) {
            Ok(mut prepared) => {
                cache.runs.append(&mut prepared.runs);
                found = cache.pages.get(&index).map(|page| page.frame.addr());
            }
            // To read, zeros will do.
            Err(_) if want == Want::Shared => {}
            Err(e) => return Err(e),
        }
    }
    if want == Want::Write {
        if found.is_none() {
            return Err(Errno::EIO);
        }
        cache.mark(shared, index);
        cache.stamp(shared);
    }
    Ok(found.map_or(Mapped::Hole, |pa| Mapped::Frame(Frame::share(pa))))
}

/// Reads into the application's memory.
pub fn read_user(
    vol: &Volume,
    shared: &Shared,
    io: &mut UserIo,
    offset: u64,
) -> Result<usize, Errno> {
    let start = io.done();
    // The application's memory may itself be a file that has to be
    // read, this one even: that cannot be waited for with the cache
    // locked. The copy fails instead, and is tried again once the page
    // is there.
    io.set_atomic(true);
    let mut stuck = 0;
    let result = loop {
        let before = io.done();
        let mut faulted = false;
        let at = offset + (before - start) as u64;
        let read = read(vol, shared, at, io.remaining(), |frame, off, n| {
            io.put_frame(frame, off, n).map(|_| ()).inspect_err(|_| {
                faulted = true;
            })
        });
        stuck = if io.done() > before { 0 } else { stuck + 1 };
        if !faulted || stuck > 1 || !io.fault_in(true) {
            break read;
        }
    };
    io.set_atomic(false);
    // A fault part of the way leaves what was copied before it.
    match result {
        Ok(_) => Ok(io.done() - start),
        Err(_) if io.done() > start => Ok(io.done() - start),
        Err(e) => Err(e),
    }
}

/// Reads into kernel memory. Returns the bytes read.
pub fn read_bytes(
    vol: &Volume,
    shared: &Shared,
    offset: u64,
    buf: &mut [u8],
) -> Result<usize, Errno> {
    let mut at = 0;
    read(vol, shared, offset, buf.len(), |frame, off, n| {
        jk_hal::frame::read(frame, off, &mut buf[at..at + n]);
        at += n;
        Ok(())
    })
}

/// Writes from the application's memory at `offset`, or at the end of
/// the file for `None`. Returns the bytes written and where they end.
pub fn write(
    vol: &Volume,
    shared: &Shared,
    io: &mut UserIo,
    offset: Option<u64>,
) -> Result<(usize, u64), Errno> {
    let mut guard = shared.cache.lock();
    guard.load(vol, shared)?;
    // Appending means "at the end, whatever it is by now": the size is
    // read under the lock the write is made under.
    let mut start = offset.unwrap_or(guard.size);
    let mut pos = start;
    let mut failure = None;
    // As in `read_user`: no page of the application's is waited for with
    // the cache locked.
    io.set_atomic(true);
    let mut stuck = 0;
    // The file's own dirty pages were written back to make room for the
    // step that comes next.
    let mut made_room = false;
    while io.remaining() > 0 && failure.is_none() {
        let cache = &mut *guard;
        let within = (pos % PAGE) as usize;
        let bytes = io.remaining().min(WRITE_STEP * PAGE_SIZE - within);
        let Some(end) = pos.checked_add(bytes as u64).filter(|end| *end <= FILE_MAX) else {
            failure = Some(Errno::EFBIG);
            break;
        };
        let first = (pos / PAGE) as u32;
        let last = ((end - 1) / PAGE) as u32;
        let old = cache.size;
        let prepared = (|| {
            if pos > old && !old.is_multiple_of(PAGE) && ((old / PAGE) as u32) < first {
                cache.settle_end(vol, shared, (old / PAGE) as u32)?;
            }
            cache.prepare(vol, shared, first, last, pos, end)
        })();
        let mut prepared = match prepared {
            Ok(prepared) => prepared,
            // Each reserved run holds a block back until it is written:
            // writing this file's back may make the room. The cache is
            // unlocked meanwhile, which a write does nowhere else: on a
            // full disk, what another thread appends may land between
            // two parts of this write.
            Err(Errno::ENOSPC)
                if !made_room
                    && (!cache.dirty.is_empty() || shared.writing.load(Ordering::Acquire)) =>
            {
                made_room = true;
                drop(guard);
                flush_file(vol, shared, false);
                guard = shared.cache.lock();
                continue;
            }
            Err(e) => {
                failure = Some(e);
                break;
            }
        };
        let mut at = pos;
        // Where the pages made for this write stop being wanted, if the
        // data does not all come.
        let mut cut = None;
        while at < end {
            let index = (at / PAGE) as u32;
            let off = (at % PAGE) as usize;
            let n = (PAGE_SIZE - off).min((end - at) as usize);
            let Some(frame) = cache.pages.get(&index).map(|page| page.frame.addr()) else {
                failure = Some(Errno::EIO);
                break;
            };
            cache.mark(shared, index);
            let before = io.done();
            if let Err(e) = io.take_frame(frame, off, n) {
                failure = Some(e);
                // The bytes that did arrive count if the page holds the
                // file's data around them. A page that was to be
                // replaced whole does not: it goes, and they with it.
                let arrived = (io.done() - before) as u64;
                if prepared.blind.contains(&index)
                    || (arrived == 0 && prepared.fresh.contains(&index))
                {
                    cut = Some(index);
                } else {
                    at += arrived;
                    // Part of a piece may have been copied before the
                    // fault: past the end of the file that must not
                    // stay, because what follows the end is zeros. A
                    // page made for this write to fill whole was not
                    // zeroed when it was made, and the file had nothing
                    // there: all the copy did not reach is zeros.
                    let made_whole = off == 0 && n == PAGE_SIZE && prepared.fresh.contains(&index);
                    let keep = if made_whole { at } else { at.max(cache.size) };
                    let start = u64::from(index) * PAGE;
                    if keep < start + PAGE {
                        let used = keep.saturating_sub(start) as usize;
                        jk_hal::frame::zero_range(frame, used, PAGE_SIZE - used);
                    }
                }
                break;
            }
            at += n as u64;
        }
        if failure.is_some() {
            // Pages made for bytes that never came: they hold zeros, or
            // less than the file has there, and must not be written.
            let cut = cut.unwrap_or(at.div_ceil(PAGE) as u32);
            let mut gone = 0;
            let mut dirty = 0;
            for index in prepared.fresh.iter().filter(|index| **index >= cut) {
                if cache.pages.remove(index).is_some() {
                    gone += 1;
                    dirty += usize::from(cache.dirty.remove(*index));
                }
            }
            DIRTY.fetch_sub(dirty, Ordering::Relaxed);
            PAGES.fetch_sub(gone, Ordering::Relaxed);
            if prepared.runs.iter().any(|run| run.block + run.len > cut) {
                vol.fs.lock().unplace_from(&mut prepared.runs, cut);
            }
        }
        cache.runs.append(&mut prepared.runs);
        made_room = false;
        stuck = if at > pos { 0 } else { stuck + 1 };
        if at > pos {
            pos = at;
            if pos > cache.size {
                cache.set_size(shared, pos);
            }
            cache.stamp(shared);
        }
        if failure == Some(Errno::EFAULT) && stuck < 2 {
            // The page the data is in may only have to be brought: with
            // the cache unlocked, as when room is made.
            drop(guard);
            let there = io.fault_in(false);
            guard = shared.cache.lock();
            if there {
                failure = None;
                if offset.is_none() && guard.size > pos {
                    // Somebody appended meanwhile: the rest goes after.
                    start += guard.size - pos;
                    pos = guard.size;
                }
            }
        }
    }
    io.set_atomic(false);
    drop(guard);
    throttle(vol, shared);
    match failure {
        Some(e) if pos == start => Err(e),
        _ => Ok(((pos - start) as usize, pos)),
    }
}

/// Sets the size of the file.
pub fn truncate(vol: &Volume, shared: &Shared, size: u64) -> Result<(), Errno> {
    if size > FILE_MAX {
        return Err(Errno::EFBIG);
    }
    // Pages and reserved blocks may go: not under a write-back's feet.
    let mut guard = lock_settled(shared);
    let cache = &mut *guard;
    cache.load(vol, shared)?;
    let old = cache.size;
    if size < old {
        // Pages past the new end leave the programs that map them too:
        // touching one again is touching nothing.
        for space in shared.mappers() {
            space.cut_file(shared, size.div_ceil(PAGE));
        }
        let keep = size.div_ceil(PAGE) as u32;
        cache.drop_from(vol, keep);
        vol.fs.lock().unpromise(shared.ino, keep);
        // What stays of the last page is followed by zeros.
        let used = (size % PAGE) as usize;
        if used != 0
            && let Some(page) = cache.pages.get(&((size / PAGE) as u32))
        {
            jk_hal::frame::zero_range(page.frame.addr(), used, PAGE_SIZE - used);
        }
        cache.set_size(shared, size);
        if size < cache.on_disk {
            vol.fs
                .lock()
                .truncate(shared.ino, size, time::realtime_ns())
                .map_err(errno)?;
            cache.on_disk = size;
        }
    } else if size > old {
        if !old.is_multiple_of(PAGE) {
            cache.settle_end(vol, shared, (old / PAGE) as u32)?;
        }
        cache.set_size(shared, size);
    }
    cache.stamp(shared);
    Ok(())
}

/// Sets space aside for the bytes from `offset` to `end`, so that writing
/// them does not find the disk full. All of it or, with `ENOSPC`, none.
pub fn set_aside(vol: &Volume, shared: &Shared, offset: u64, end: u64) -> Result<(), Errno> {
    if end > FILE_MAX {
        return Err(Errno::EFBIG);
    }
    let (first, last) = ((offset / PAGE) as u32, end.div_ceil(PAGE) as u32);
    let guard = lock_settled(shared);
    // The dirty pages have their blocks already, which the file system
    // does not know as the file's until they are written.
    let mut placed: Vec<Range<u32>> = guard
        .runs
        .iter()
        .map(|run| run.block..run.block + run.len)
        .collect();
    placed.sort_unstable_by_key(|run| run.start);
    let mut holes: Vec<Range<u32>> = Vec::new();
    let mut at = first;
    for run in placed {
        if run.start > at && at < last {
            holes.push(at..run.start.min(last));
        }
        at = at.max(run.end);
    }
    if at < last {
        holes.push(at..last);
    }
    let mut fs = vol.fs.lock();
    let before = fs.promised(shared.ino);
    for (i, hole) in holes.iter().enumerate() {
        let mut result = fs.promise(shared.ino, hole.start, hole.end - hole.start);
        if result == Err(FsError::NoSpace) {
            // What was removed lately is free once the journal has let
            // go of it.
            result = fs
                .sync()
                .and_then(|()| fs.checkpoint())
                .and_then(|()| fs.promise(shared.ino, hole.start, hole.end - hole.start));
        }
        if let Err(e) = result {
            // A file that had nothing set aside is left so. Of one that
            // had, more than it had may stay: it is the file's to use.
            if before == 0 && i > 0 {
                fs.unpromise(shared.ino, 0);
            }
            return Err(errno(e));
        }
    }
    Ok(())
}

/// The size of the file as applications see it.
pub fn size(vol: &Volume, shared: &Shared) -> Result<u64, Errno> {
    let mut cache = shared.cache.lock();
    cache.load(vol, shared)?;
    Ok(cache.size)
}

/// Writes the file's dirty pages to the disk and records them in the
/// file. What makes them durable is the commit the caller asks for next.
/// Fails if any write of this file was lost since the last call.
///
/// With `data_only` what is recorded is what reading the data back
/// needs: not the time of a change that wrote over existing bytes.
///
/// Returns whether the commit was made here as well, so that the caller
/// has nothing left to do.
pub fn flush(vol: &Volume, shared: &Shared, data_only: bool) -> Result<bool, Errno> {
    let mut durable = false;
    loop {
        match write_back_for(vol, shared, data_only, true) {
            Back::Nothing => break,
            Back::Written => durable = false,
            Back::Durable => durable = true,
        }
    }
    ROOM.wake_all();
    shared.cache.lock().error.take().map_or(Ok(durable), Err)
}

/// Forgets everything of a file that is being removed.
pub fn discard(vol: &Volume, shared: &Shared) {
    let mut cache = lock_settled(shared);
    cache.drop_from(vol, 0);
    cache.meta = false;
    ROOM.wake_all();
}

/// Writes back the files of the volume that have something to write.
/// With `every`, none is passed over: not even one that another thread
/// is writing back right now, which the flag alone would not show.
///
/// A first batch of each file travels together with those of other
/// files, [`BATCH`] pages at a time. A file that another thread is
/// writing back is not waited for while batches are held here: two
/// threads that did would wait for each other. It gets its turn after,
/// as does a file with more than one batch.
pub fn flush_all(vol: &Volume, every: bool) {
    flush_down_to(vol, every, 0);
}

/// [`flush_all`] that stops once no more than `enough` pages are dirty
/// in all: what the flusher does when writers are ahead of it. Writing
/// on until nothing is dirty would chase a program that is writing, a
/// few pages a time, each a request to the device and a change to the
/// file of its own; stopping lets the pages gather into whole batches
/// again.
fn flush_down_to(vol: &Volume, every: bool, enough: usize) {
    let mut group: Vec<(Arc<Shared>, Batch)> = Vec::new();
    let mut later: Vec<Arc<Shared>> = Vec::new();
    let mut pages = 0;
    let send = |group: &mut Vec<(Arc<Shared>, Batch)>| {
        let batches: Vec<(&Shared, &Batch)> = group
            .iter()
            .map(|(shared, batch)| (&**shared, batch))
            .collect();
        let outcomes = carry(vol, &batches);
        for ((shared, batch), outcome) in group.iter().zip(outcomes) {
            finish(vol, shared, batch, outcome);
        }
        group.clear();
        ROOM.wake_all();
    };
    for shared in vol.files() {
        if !(shared.wants.swap(false, Ordering::AcqRel) || every) {
            continue;
        }
        let taken = {
            let mut cache = shared.cache.lock();
            if shared.writing.load(Ordering::Acquire) {
                None
            } else {
                let batch = cache.begin(&shared, false);
                if batch.is_some() {
                    shared.writing.store(true, Ordering::Release);
                }
                Some(batch)
            }
        };
        match taken {
            None => later.push(shared),
            Some(None) => {}
            Some(Some(batch)) => {
                pages += batch.pages.len();
                if batch.more {
                    later.push(shared.clone());
                }
                group.push((shared, batch));
                if pages >= BATCH {
                    send(&mut group);
                    pages = 0;
                }
            }
        }
    }
    send(&mut group);
    for shared in later {
        // A batch at a time: whoever writes to the file gets in between
        // two of them.
        loop {
            if enough != 0 && DIRTY.load(Ordering::Relaxed) <= enough {
                // Left with pages to write: it is looked at again.
                shared.wants.store(true, Ordering::Release);
                break;
            }
            if !write_back(vol, &shared, false) {
                break;
            }
            ROOM.wake_all();
        }
    }
    ROOM.wake_all();
}

/// After a write: holds the writer back while the disk cannot keep up,
/// so that dirty pages do not take all the memory.
fn throttle(vol: &Volume, shared: &Shared) {
    let limit = dirty_limit();
    let dirty = DIRTY.load(Ordering::Relaxed);
    if dirty > limit / 2 {
        kick();
    }
    if dirty > limit {
        // The writer sends a batch of its own file first, unless the
        // flusher is on it: four writers keep four times the requests
        // in flight that the flusher alone does.
        if !shared.writing.load(Ordering::Acquire) {
            write_back(vol, shared, false);
        }
        if DIRTY.load(Ordering::Relaxed) <= limit {
            return;
        }
        if FLUSHER.load(Ordering::Acquire) {
            ROOM.wait_until(|| {
                DIRTY.load(Ordering::Relaxed) <= limit || !FLUSHER.load(Ordering::Acquire)
            });
        } else {
            flush_file(vol, shared, false);
        }
    }
}

/// Pages [`trim`] takes from a file with its cache locked once.
const TRIM_STEP: usize = 2048;

/// Gives memory back while the cache is crowded: pages the disk has a
/// copy of, from the files used longest ago. A file somebody is working
/// on is skipped.
fn trim(vol: &Volume) {
    if !crowded() {
        return;
    }
    let mut files = vol.files();
    files.sort_unstable_by_key(|shared| shared.used.load(Ordering::Relaxed));
    for shared in files {
        // All this file can give before the next, which was used more
        // recently, gives any: a piece at a time, so that whoever reads
        // it is not kept out for long.
        loop {
            if !crowded() {
                return;
            }
            let Some(mut cache) = shared.cache.try_lock() else {
                break;
            };
            if cache.evict(0..0, TRIM_STEP) == 0 {
                break;
            }
        }
    }
}

/// Evicts up to `want` pages the disk has a copy of, from the files used
/// longest ago. Returns how many.
fn shed(vol: &Volume, want: usize) -> usize {
    let mut files = vol.files();
    files.sort_unstable_by_key(|shared| shared.used.load(Ordering::Relaxed));
    let mut freed = 0;
    for shared in files {
        if freed >= want {
            break;
        }
        if let Some(mut cache) = shared.cache.try_lock() {
            freed += cache.evict(0..0, want - freed);
        }
    }
    freed
}

/// How much an allocation that failed asks the cache for: enough that
/// the next few thousand do not fail too.
const RECLAIM: usize = 1024;

/// Gives memory back now, for an allocation that just failed: the cache
/// holds whatever nobody else has asked for, and the flusher's next look
/// may be a second away. Pages the disk has go first; if there are none,
/// the dirty ones are written and then go. Whether anything was freed.
///
/// May sleep, and takes the locks a write-back takes: for callers that
/// hold nothing.
pub fn reclaim() -> bool {
    let volumes = super::disk::volumes();
    if volumes.iter().any(|vol| shed(vol, RECLAIM) > 0) {
        return true;
    }
    if DIRTY.load(Ordering::Relaxed) == 0 || !FLUSHER.load(Ordering::Acquire) {
        return false;
    }
    volumes.iter().any(|vol| {
        if !vol.read_only {
            flush_all(vol, false);
        }
        shed(vol, RECLAIM) > 0
    })
}

/// Drops what the volume remembers of files nobody uses and nothing is
/// cached of.
fn tidy(vol: &Volume) {
    for shared in vol.files() {
        if let Some(cache) = shared.cache.try_lock()
            && cache.pages.is_empty()
            && cache.dirty.is_empty()
            && !shared.writing.load(Ordering::Acquire)
            && !cache.meta
            && cache.error.is_none()
        {
            vol.forget(&shared, false);
        }
    }
}

/// Starts the thread that writes dirty pages back, commits what nobody
/// synced, and keeps the cache within its share of memory.
pub fn start() {
    ZERO.call_once(|| Frame::alloc().expect("no memory for the page of zeros"));
    let started = sched::spawn(
        sched::Spawn {
            name: "flusher",
            process: None,
            tls: None,
            inherit: false,
        },
        flusher,
    );
    if started.is_some() {
        FLUSHER.store(true, Ordering::Release);
    } else {
        klog!("no memory for the flusher thread: writes go to the disk as they are made");
    }
}

fn flusher() {
    let mut committed = jk_hal::time::now_ns();
    loop {
        let now = jk_hal::time::now_ns();
        WORK.wait(Some(now + TICK_NS), false, || {
            KICKED.swap(false, Ordering::AcqRel)
        });
        let now = jk_hal::time::now_ns();
        let due = now >= committed + COMMIT_INTERVAL_NS;
        let behind = DIRTY.load(Ordering::Relaxed) > dirty_limit() / 2;
        if due {
            committed = now;
        }
        for vol in super::disk::volumes() {
            let read_only = vol.read_only;
            if !read_only && due {
                flush_all(&vol, false);
            } else if !read_only && behind {
                flush_down_to(&vol, false, dirty_limit() / 4);
            }
            vol.reap();
            trim(&vol);
            if !due {
                continue;
            }
            tidy(&vol);
            if read_only {
                continue;
            }
            let mut fs = vol.fs.lock();
            if fs.dirty()
                && let Err(e) = fs.commit_at(time::realtime_ns())
            {
                report!(
                    crate::log::ERR,
                    "file system: commit failed: {e:?}; nothing more is written"
                );
                drop(fs);
                FLUSHER.store(false, Ordering::Release);
                ROOM.wake_all();
                return;
            }
        }
    }
}
