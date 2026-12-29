//! Memory that processes share: what `mmap(MAP_SHARED | MAP_ANONYMOUS)`
//! gives, the files of `/dev/shm` (`shm_open`), `memfd_create` and the
//! segments of System V (`shmget`).
//!
//! All of them are an [`Object`]: pages that exist from their first use
//! and that every address space mapping the object sees. The object holds
//! one reference to each of its frames and every page table entry holds
//! another, so the memory lasts as long as anybody can reach it.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::{S_IFREG, Stat};
use jk_hal::addr::PAGE_SIZE;
use jk_hal::sync::SpinLock;

use super::frames::Frame;
use crate::fs::File;
use crate::sched::Tid;
use crate::uaccess::UserIo;

/// Memory that is nobody's in particular.
pub struct Object {
    id: u64,
    /// Pages by index. One that was never touched is not here.
    pages: SpinLock<BTreeMap<u64, Frame>>,
    /// Bytes: what a fault or a read past it finds nothing at.
    size: AtomicU64,
}

/// No memory for a page.
#[derive(Debug)]
pub struct OutOfMemory;

impl Object {
    pub fn new(size: u64) -> Arc<Self> {
        Arc::new(Self {
            id: super::space::new_id(),
            pages: SpinLock::new(BTreeMap::new()),
            size: AtomicU64::new(size),
        })
    }

    /// A number no other object and no address space of this boot has.
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn size(&self) -> u64 {
        self.size.load(Ordering::Acquire)
    }

    /// The page with index `index`, made of zeroes if it was never
    /// touched and `make` is set. `Ok(None)` for a page that is not
    /// there: past the end, or untouched and not to be made.
    pub fn page(&self, index: u64, make: bool) -> Result<Option<Frame>, OutOfMemory> {
        if index >= self.size().div_ceil(PAGE_SIZE as u64) {
            return Ok(None);
        }
        let mut pages = self.pages.lock();
        if let Some(frame) = pages.get(&index) {
            return Ok(Some(frame.clone()));
        }
        if !make {
            return Ok(None);
        }
        let frame = Frame::alloc().ok_or(OutOfMemory)?;
        pages.insert(index, frame.clone());
        Ok(Some(frame))
    }

    /// Sets the size. The pages past a smaller one go back; a mapping
    /// that still has one keeps it until it lets go.
    pub fn resize(&self, size: u64) {
        let gone = {
            let mut pages = self.pages.lock();
            self.size.store(size, Ordering::Release);
            let keep = size.div_ceil(PAGE_SIZE as u64);
            let gone = pages.split_off(&keep);
            // What is left of the last page past the new end reads as
            // zeroes if the object grows again.
            if !size.is_multiple_of(PAGE_SIZE as u64)
                && let Some(last) = pages.get(&(keep - 1))
            {
                let from = (size % PAGE_SIZE as u64) as usize;
                jk_hal::frame::zero_range(last.addr(), from, PAGE_SIZE - from);
            }
            gone
        };
        drop(gone);
    }

    /// Gives the object its pages from `offset` to `end`, and that size
    /// if it was smaller: touching them does not find the memory gone.
    /// All of them or none.
    pub fn allocate(&self, offset: u64, end: u64) -> Result<(), Errno> {
        let page = PAGE_SIZE as u64;
        let mut made = Vec::new();
        for index in offset / page..end.div_ceil(page) {
            if self.pages.lock().contains_key(&index) {
                continue;
            }
            let frame = loop {
                match Frame::alloc() {
                    Some(frame) => break Some(frame),
                    // The page cache has what nobody had asked for.
                    None if crate::fs::cache::reclaim() => {}
                    None => break None,
                }
            };
            let Some(frame) = frame else {
                return Err(Errno::ENOSPC);
            };
            made.push((index, frame));
        }
        let mut pages = self.pages.lock();
        for (index, frame) in made {
            // One that somebody touched meanwhile stays.
            pages.entry(index).or_insert(frame);
        }
        self.size.fetch_max(end, Ordering::AcqRel);
        Ok(())
    }

    /// Makes `len` bytes from `offset` zeroes. The pages stay, zeroed:
    /// whoever has one mapped has to see it.
    pub fn zero(&self, offset: u64, len: u64) {
        let page = PAGE_SIZE as u64;
        let end = offset.saturating_add(len).min(self.size());
        if offset >= end {
            return;
        }
        let pages = self.pages.lock();
        for (index, frame) in pages.range(offset / page..end.div_ceil(page)) {
            let from = offset.saturating_sub(index * page) as usize;
            let to = (end - index * page).min(page) as usize;
            jk_hal::frame::zero_range(frame.addr(), from, to - from);
        }
    }

    fn read_at(&self, io: &mut UserIo, offset: u64) -> Result<usize, Errno> {
        let size = self.size();
        let mut at = offset;
        while io.remaining() > 0 && at < size {
            let (index, off) = (at / PAGE_SIZE as u64, (at % PAGE_SIZE as u64) as usize);
            let want = (PAGE_SIZE - off)
                .min(io.remaining())
                .min((size - at) as usize);
            let page = self.page(index, false).map_err(|_| Errno::ENOMEM)?;
            let moved = match page {
                Some(frame) => io.put_frame(frame.addr(), off, want),
                None => io.put(&[0u8; PAGE_SIZE][..want]),
            };
            match moved {
                Ok(0) => break,
                Ok(n) => at += n as u64,
                Err(e) if at == offset => return Err(e),
                Err(_) => break,
            }
        }
        Ok((at - offset) as usize)
    }

    fn write_at(&self, io: &mut UserIo, offset: u64) -> Result<usize, Errno> {
        let end = offset
            .checked_add(io.remaining() as u64)
            .filter(|end| *end <= i64::MAX as u64)
            .ok_or(Errno::EFBIG)?;
        if end > self.size() {
            // Grows without giving anything back.
            let _pages = self.pages.lock();
            self.size.fetch_max(end, Ordering::AcqRel);
        }
        let mut at = offset;
        while io.remaining() > 0 {
            let (index, off) = (at / PAGE_SIZE as u64, (at % PAGE_SIZE as u64) as usize);
            let want = (PAGE_SIZE - off).min(io.remaining());
            let frame = self
                .page(index, true)
                .map_err(|_| Errno::ENOSPC)?
                .ok_or(Errno::EIO)?;
            match io.take_frame(frame.addr(), off, want) {
                Ok(0) => break,
                Ok(n) => at += n as u64,
                Err(e) if at == offset => return Err(e),
                Err(_) => break,
            }
        }
        Ok((at - offset) as usize)
    }
}

/// An open file that is memory: of `/dev/shm`, or of `memfd_create`.
pub struct MemFile {
    pub object: Arc<Object>,
    mode: AtomicU32,
    made: u64,
}

impl MemFile {
    fn new(mode: u32) -> Arc<Self> {
        Arc::new(Self {
            object: Object::new(0),
            mode: AtomicU32::new(mode & 0o7777),
            made: crate::time::realtime_ns(),
        })
    }
}

impl File for MemFile {
    fn seekable(&self) -> bool {
        true
    }

    fn read_at(&self, io: &mut UserIo, offset: u64) -> Result<usize, Errno> {
        self.object.read_at(io, offset)
    }

    fn write_at(&self, io: &mut UserIo, offset: Option<u64>) -> Result<(usize, u64), Errno> {
        let at = offset.unwrap_or_else(|| self.object.size());
        let n = self.object.write_at(io, at)?;
        Ok((n, at + n as u64))
    }

    fn size(&self) -> Result<u64, Errno> {
        Ok(self.object.size())
    }

    fn truncate(&self, size: u64) -> Result<(), Errno> {
        self.object.resize(size);
        Ok(())
    }

    fn sync(&self, _data_only: bool) -> Result<(), Errno> {
        // Memory is as durable as it will ever be.
        Ok(())
    }

    fn stat(&self) -> Stat {
        let size = self.object.size();
        Stat {
            ino: self.object.id(),
            mode: S_IFREG | self.mode.load(Ordering::Relaxed),
            nlink: 1,
            size,
            blksize: PAGE_SIZE as u32,
            blocks: size.div_ceil(512),
            atime: self.made,
            mtime: self.made,
            ctime: self.made,
            ..Stat::default()
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The files of `/dev/shm`, by name. There are no directories in it.
static NAMED: SpinLock<BTreeMap<Vec<u8>, Arc<MemFile>>> = SpinLock::new(BTreeMap::new());

/// Most names `/dev/shm` holds: what a program that never unlinks can use.
const MAX_NAMED: usize = 4096;

/// The name in `/dev/shm` a path is for, if it is one of its files.
pub fn name_of(path: &[u8]) -> Option<&[u8]> {
    let name = path.strip_prefix(b"/dev/shm/")?;
    (!name.is_empty() && !name.contains(&b'/') && name != b"." && name != b"..").then_some(name)
}

/// Opens the file `name` of `/dev/shm`, as `open` with these flags does.
pub fn open_named(
    name: &[u8],
    create: bool,
    exclusive: bool,
    truncate: bool,
    mode: u32,
) -> Result<Arc<MemFile>, Errno> {
    if name.len() > 255 {
        return Err(Errno::ENAMETOOLONG);
    }
    let mut named = NAMED.lock();
    let file = match named.get(name) {
        Some(_) if create && exclusive => return Err(Errno::EEXIST),
        Some(file) => file.clone(),
        None if !create => return Err(Errno::ENOENT),
        None if named.len() >= MAX_NAMED => return Err(Errno::ENOSPC),
        None => {
            let file = MemFile::new(mode);
            named.insert(name.to_vec(), file.clone());
            file
        }
    };
    drop(named);
    if truncate {
        file.object.resize(0);
    }
    Ok(file)
}

/// The file `name` of `/dev/shm`, if there is one.
pub fn find_named(name: &[u8]) -> Option<Arc<MemFile>> {
    NAMED.lock().get(name).cloned()
}

/// Takes the name away. The memory stays for who has it open or mapped.
pub fn unlink_named(name: &[u8]) -> Result<(), Errno> {
    NAMED.lock().remove(name).map(drop).ok_or(Errno::ENOENT)
}

/// The names in `/dev/shm`.
pub fn names() -> Vec<Vec<u8>> {
    NAMED.lock().keys().cloned().collect()
}

/// A file of memory with no name (`memfd_create`).
pub fn anonymous_file() -> Arc<MemFile> {
    MemFile::new(0o777)
}

// ---------------------------------------------------------------- System V

pub const IPC_PRIVATE: i32 = 0;
pub const IPC_CREAT: usize = 0o1000;
pub const IPC_EXCL: usize = 0o2000;
pub const IPC_RMID: usize = 0;
pub const IPC_SET: usize = 1;
pub const IPC_STAT: usize = 2;

struct Segment {
    key: i32,
    object: Arc<Object>,
    mode: u32,
    /// Attachments, in every process.
    attached: u64,
    /// Marked to go when the last attachment does (`IPC_RMID`).
    removed: bool,
    creator: Tid,
    last: Tid,
    attach_time: u64,
    detach_time: u64,
    change_time: u64,
}

static SEGMENTS: SpinLock<BTreeMap<u32, Segment>> = SpinLock::new(BTreeMap::new());
static NEXT_SEGMENT: AtomicU32 = AtomicU32::new(1);
/// Most segments at once (`SHMMNI` on Linux).
const MAX_SEGMENTS: usize = 4096;

/// What `shmctl(IPC_STAT)` reports.
pub struct SegmentInfo {
    pub key: i32,
    pub mode: u32,
    pub size: u64,
    pub attached: u64,
    pub creator: Tid,
    pub last: Tid,
    pub attach_time: u64,
    pub detach_time: u64,
    pub change_time: u64,
}

/// `shmget`: the identifier of the segment with `key`, made if `flags`
/// say so.
pub fn segment_get(key: i32, size: usize, flags: usize, pid: Tid) -> Result<u32, Errno> {
    let mut segments = SEGMENTS.lock();
    if key != IPC_PRIVATE
        && let Some((id, segment)) = segments.iter().find(|(_, s)| s.key == key && !s.removed)
    {
        if flags & IPC_CREAT != 0 && flags & IPC_EXCL != 0 {
            return Err(Errno::EEXIST);
        }
        if size as u64 > segment.object.size() {
            return Err(Errno::EINVAL);
        }
        return Ok(*id);
    }
    if key != IPC_PRIVATE && flags & IPC_CREAT == 0 {
        return Err(Errno::ENOENT);
    }
    let (total, _) = super::frames::usage();
    if size == 0 || size > total * PAGE_SIZE {
        return Err(Errno::EINVAL);
    }
    if segments.len() >= MAX_SEGMENTS {
        return Err(Errno::ENOSPC);
    }
    let id = NEXT_SEGMENT.fetch_add(1, Ordering::Relaxed);
    segments.insert(
        id,
        Segment {
            key,
            object: Object::new(size.next_multiple_of(PAGE_SIZE) as u64),
            mode: flags as u32 & 0o777,
            attached: 0,
            removed: false,
            creator: pid,
            last: 0,
            attach_time: 0,
            detach_time: 0,
            change_time: crate::time::realtime_ns(),
        },
    );
    Ok(id)
}

/// Counts one more attachment of segment `id` and gives its memory.
pub fn segment_attach(id: u32, pid: Tid) -> Result<Arc<Object>, Errno> {
    let mut segments = SEGMENTS.lock();
    let segment = segments.get_mut(&id).ok_or(Errno::EINVAL)?;
    segment.attached += 1;
    segment.last = pid;
    segment.attach_time = crate::time::realtime_ns();
    Ok(segment.object.clone())
}

/// Counts one more attachment of segment `id`: a process that has it
/// attached made a copy of itself.
pub fn segment_inherit(id: u32) {
    if let Some(segment) = SEGMENTS.lock().get_mut(&id) {
        segment.attached += 1;
    }
}

/// Counts one attachment of segment `id` less. The segment goes with the
/// last one if it was marked to.
pub fn segment_detach(id: u32, pid: Tid) {
    let gone = {
        let mut segments = SEGMENTS.lock();
        let Some(segment) = segments.get_mut(&id) else {
            return;
        };
        segment.attached = segment.attached.saturating_sub(1);
        segment.last = pid;
        segment.detach_time = crate::time::realtime_ns();
        if segment.removed && segment.attached == 0 {
            segments.remove(&id)
        } else {
            None
        }
    };
    drop(gone);
}

/// `shmctl(IPC_RMID)`: the segment goes when nobody has it attached, and
/// its key is free now.
pub fn segment_remove(id: u32) -> Result<(), Errno> {
    let gone = {
        let mut segments = SEGMENTS.lock();
        let segment = segments.get_mut(&id).ok_or(Errno::EINVAL)?;
        segment.removed = true;
        segment.key = IPC_PRIVATE;
        if segment.attached == 0 {
            segments.remove(&id)
        } else {
            None
        }
    };
    drop(gone);
    Ok(())
}

/// `shmctl(IPC_SET)`: the permission bits.
pub fn segment_set_mode(id: u32, mode: u32) -> Result<(), Errno> {
    let mut segments = SEGMENTS.lock();
    let segment = segments.get_mut(&id).ok_or(Errno::EINVAL)?;
    segment.mode = mode & 0o777;
    segment.change_time = crate::time::realtime_ns();
    Ok(())
}

pub fn segment_info(id: u32) -> Result<SegmentInfo, Errno> {
    let segments = SEGMENTS.lock();
    let s = segments.get(&id).ok_or(Errno::EINVAL)?;
    Ok(SegmentInfo {
        key: s.key,
        // Linux shows the mark in the mode (`SHM_DEST`).
        mode: s.mode | if s.removed { 0o1000 } else { 0 },
        size: s.object.size(),
        attached: s.attached,
        creator: s.creator,
        last: s.last,
        attach_time: s.attach_time,
        detach_time: s.detach_time,
        change_time: s.change_time,
    })
}
