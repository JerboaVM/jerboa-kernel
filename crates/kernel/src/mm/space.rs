//! Address spaces.
//!
//! An address space is a set of mappings (what the application asked for)
//! and a page table (what the CPU sees). Pages are created on first touch:
//! a fault looks the address up in the mappings and maps a frame, zeroed or
//! filled from the mapping's backing. Frames are reference counted, so a
//! frame shared by two address spaces is copied only when one of them
//! writes to it.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;

use jk_core::abi::errno::Errno;
use jk_core::layout::Layout;
use jk_hal::addr::{PAGE_SIZE, PhysAddr, USER_END, align_down, align_up};
use jk_hal::paging::{MapError, PageTable, Prot};
use jk_hal::sync::SpinLock;

use super::frames::{self, Frame};
use super::shm::Object;
use crate::fs::cache::{Mapped, Shared, Want};
use crate::fs::disk::Node;

/// What the application may do with a mapping: `PROT_READ`, `PROT_WRITE`,
/// `PROT_EXEC`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Perm(pub u8);

impl Perm {
    pub const NONE: Perm = Perm(0);
    pub const R: Perm = Perm(1);
    pub const W: Perm = Perm(2);
    pub const X: Perm = Perm(4);
    pub const RW: Perm = Perm(3);
    pub const RX: Perm = Perm(5);

    /// Whether every permission of `other` is in `self`.
    pub fn allows(self, other: Perm) -> bool {
        self.0 & other.0 == other.0
    }

    /// The page table permissions, or `None` when nothing is allowed. A
    /// page that may be written or executed can also be read: neither
    /// architecture can express otherwise.
    fn prot(self) -> Option<Prot> {
        if self.0 & 7 == 0 {
            return None;
        }
        let mut p = Prot::READ;
        if self.allows(Perm::W) {
            p = p | Prot::WRITE;
        }
        if self.allows(Perm::X) {
            p = p | Prot::EXEC;
        }
        Some(p)
    }
}

/// Where the first contents of a mapping's pages come from.
#[derive(Clone)]
pub enum Backing {
    /// Zeroes.
    Anonymous,
    /// The boot payload: the bytes at `addr` for the first `len` bytes of
    /// the mapping (counted from the mapping's first page), zeroes after.
    Payload { addr: PhysAddr, len: usize },
    /// One frame the kernel owns, mapped as it is instead of copied: every
    /// address space that maps it sees the same memory. For a mapping of
    /// one page that the application cannot write (a write gets a private
    /// copy, like any shared frame).
    Shared(PhysAddr),
    /// A file: its bytes from `offset`, a multiple of the page size, for
    /// the first `len` bytes of the mapping, zeroes after. A page is read
    /// when it is first touched, and is the page cache's own frame for as
    /// long as nobody writes to it through the mapping.
    File {
        node: Arc<Node>,
        offset: u64,
        len: usize,
        /// The mapping was made with `MAP_SHARED`: its pages are the
        /// file's, and a write through it is a write to the file.
        shared: bool,
        /// The descriptor it was made from was open for writing: a
        /// shared mapping may be written to, now or after `mprotect`.
        writable: bool,
    },
    /// Memory that is nobody's in particular (`mm::shm`): its pages from
    /// `offset`, a multiple of the page size. A shared mapping has the
    /// object's own pages; a private one has copies of them, made when
    /// it first touches each.
    Memory {
        object: Arc<Object>,
        offset: u64,
        shared: bool,
    },
}

/// What the child of a `fork` gets of a mapping.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Inherit {
    /// Its contents.
    #[default]
    Copy,
    /// The mapping, reading as zeroes: what a random number generator
    /// asks for, so that two processes do not draw the same numbers
    /// (`MADV_WIPEONFORK`).
    Wipe,
    /// Nothing: the range is not mapped (`MADV_DONTFORK`).
    Nothing,
}

#[derive(Clone)]
struct Mapping {
    end: usize,
    perm: Perm,
    backing: Backing,
    inherit: Inherit,
}

impl Mapping {
    /// The mapping that starts `skip` bytes into this one.
    fn tail(&self, skip: usize) -> Mapping {
        Mapping {
            end: self.end,
            perm: self.perm,
            backing: self.backing.after(skip),
            inherit: self.inherit,
        }
    }
}

impl Backing {
    /// Whether the pages are somebody's besides the address space that
    /// maps them: a write goes to them, not to a copy.
    fn is_shared(&self) -> bool {
        matches!(
            self,
            Backing::File { shared: true, .. } | Backing::Memory { shared: true, .. }
        )
    }

    /// What backs the memory `skip` bytes into a mapping backed by this.
    fn after(&self, skip: usize) -> Backing {
        match self {
            Backing::Anonymous => Backing::Anonymous,
            Backing::Payload { addr, len } => Backing::Payload {
                addr: PhysAddr(addr.0 + skip as u64),
                len: len.saturating_sub(skip),
            },
            // A shared frame is one page: there is nothing after it.
            Backing::Shared(pa) if skip == 0 => Backing::Shared(*pa),
            Backing::Shared(_) => Backing::Anonymous,
            Backing::File {
                node,
                offset,
                len,
                shared,
                writable,
            } => Backing::File {
                node: node.clone(),
                offset: offset + skip as u64,
                len: len.saturating_sub(skip),
                shared: *shared,
                writable: *writable,
            },
            Backing::Memory {
                object,
                offset,
                shared,
            } => Backing::Memory {
                object: object.clone(),
                offset: offset + skip as u64,
                shared: *shared,
            },
        }
    }

    /// The same for a mapping of `size` bytes that is resized to
    /// `new_size`: memory stays memory, and a file goes on being the
    /// file for as far as the mapping now reaches. `None` for what cannot
    /// be resized: a mapping only part of which is a file, or the
    /// kernel's own pages.
    fn resized(&self, size: usize, new_size: usize) -> Option<Backing> {
        match self {
            Backing::Anonymous => Some(Backing::Anonymous),
            Backing::Memory { .. } => Some(self.clone()),
            Backing::File {
                node,
                offset,
                len,
                shared,
                writable,
            } if *len >= size => {
                offset.checked_add(new_size as u64)?;
                Some(Backing::File {
                    node: node.clone(),
                    offset: *offset,
                    len: new_size,
                    shared: *shared,
                    writable: *writable,
                })
            }
            _ => None,
        }
    }

    /// Whether a mapping of `size` bytes backed by this and one backed by
    /// `next` right after it are one mapping in two pieces.
    fn continues(&self, size: usize, next: &Backing) -> bool {
        match (self, next) {
            (Backing::Anonymous, Backing::Anonymous) => true,
            (
                Backing::Memory {
                    object,
                    offset,
                    shared,
                },
                Backing::Memory {
                    object: next_object,
                    offset: next_offset,
                    shared: next_shared,
                },
            ) => {
                Arc::ptr_eq(object, next_object)
                    && shared == next_shared
                    && offset.checked_add(size as u64) == Some(*next_offset)
            }
            (
                Backing::File {
                    node,
                    offset,
                    len,
                    shared,
                    writable,
                },
                Backing::File {
                    node: next_node,
                    offset: next_offset,
                    shared: next_shared,
                    writable: next_writable,
                    ..
                },
            ) => {
                Arc::ptr_eq(node, next_node)
                    && shared == next_shared
                    && writable == next_writable
                    && *len == size
                    && offset.checked_add(size as u64) == Some(*next_offset)
            }
            _ => false,
        }
    }
}

/// Why a fault could not be resolved.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FaultError {
    /// No mapping covers the address.
    Unmapped,
    /// The mapping does not allow the access.
    Denied,
    /// No memory for the page.
    OutOfMemory,
    /// The page is a file's and has to be read, which this caller cannot
    /// wait for.
    Later,
    /// The page is a file's and cannot be had: reading it failed, or the
    /// file ends before it.
    Io,
}

/// A page of a file, got for a fault that could not go on without it.
struct Fetched {
    node: Arc<Node>,
    offset: u64,
    want: Want,
    page: Mapped,
}

/// How far one attempt at a fault got.
enum Step {
    Done,
    /// The page at `offset` of the file is needed.
    Fetch(Arc<Node>, u64, Want),
}

/// Lowest address a mapping may have: keeps null pointer dereferences faults.
pub const MAP_MIN: usize = 0x1_0000;
/// Most the initial stack may grow to.
pub const STACK_SIZE: usize = 8 << 20;

struct Inner {
    table: PageTable,
    /// Mappings by start address; they never overlap.
    mappings: BTreeMap<usize, Mapping>,
    /// Frames of pages made inaccessible with `PROT_NONE`, kept so the
    /// contents are back if the pages are made accessible again.
    hidden: BTreeMap<usize, Frame>,
    brk_start: usize,
    brk: usize,
    /// Where the movable parts are in this address space.
    layout: Layout,
    /// Whether frames of this address space may be shared with another one.
    shared: bool,
}

/// Where `mmap` should put a mapping.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    /// Wherever the kernel finds room.
    Any,
    /// At this address if it is free, otherwise wherever there is room.
    Hint(usize),
    /// Wherever there is room below this address.
    Below(usize),
    /// Exactly here, replacing what is mapped (`MAP_FIXED`).
    Fixed(usize),
    /// Exactly here, or `EEXIST` if anything is mapped there
    /// (`MAP_FIXED_NOREPLACE`).
    FixedNoReplace(usize),
}

/// The memory of a process.
pub struct AddressSpace {
    inner: SpinLock<Inner>,
    id: u64,
}

static NEXT_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// A number for an address space or for memory that several share: what
/// a futex is told apart by.
pub fn new_id() -> u64 {
    NEXT_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
}

impl AddressSpace {
    /// An empty address space.
    pub fn new(layout: Layout) -> Option<Arc<Self>> {
        let table = PageTable::new()?;
        Some(Arc::new(Self {
            inner: SpinLock::new(Inner {
                table,
                mappings: BTreeMap::new(),
                hidden: BTreeMap::new(),
                brk_start: 0,
                brk: 0,
                layout,
                shared: false,
            }),
            id: new_id(),
        }))
    }

    /// A copy of this address space for a new process (`fork`): the same
    /// mappings, and the same frames until one of the two writes to a
    /// page, which then gets its own. `None` without memory for the page
    /// table.
    pub fn fork(&self) -> Option<Arc<Self>> {
        let mut inner = self.inner.lock();
        let mut copy = Inner {
            table: PageTable::new()?,
            mappings: inner
                .mappings
                .iter()
                .filter(|(_, m)| m.inherit != Inherit::Nothing)
                .map(|(start, m)| (*start, m.clone()))
                .collect(),
            hidden: BTreeMap::new(),
            brk_start: inner.brk_start,
            brk: inner.brk,
            layout: inner.layout,
            shared: true,
        };
        let Inner {
            table,
            mappings,
            hidden,
            shared,
            ..
        } = &mut *inner;
        // From here on a page of either may be the other's as well.
        *shared = true;
        let mut complete = true;
        for (start, m) in mappings.iter() {
            // A page of a shared mapping is not copied on a write: the
            // copy finds it again when it touches it, as this one did.
            if m.backing.is_shared() || m.inherit != Inherit::Copy {
                continue;
            }
            table.update(*start, m.end, &mut |va, pa, prot| {
                if !complete {
                    return None;
                }
                let read_only = prot.without(Prot::WRITE).without(Prot::USER);
                let frame = Frame::share(pa);
                match copy.table.map(va, pa, read_only) {
                    Ok(()) => {
                        let _ = frame.into_raw();
                    }
                    Err(_) => {
                        complete = false;
                        return None;
                    }
                }
                prot.contains(Prot::WRITE).then_some(read_only)
            });
        }
        if !complete {
            // What was copied goes with `copy`; the pages made read-only
            // here become writable again at their next write.
            return None;
        }
        for (start, m) in mappings.iter() {
            if m.inherit != Inherit::Copy {
                continue;
            }
            for (va, frame) in hidden.range(*start..m.end) {
                copy.hidden.insert(*va, frame.clone());
            }
        }
        drop(inner);
        let copy = Arc::new(Self {
            inner: SpinLock::new(copy),
            id: new_id(),
        });
        // A file that is mapped has to find the new address space too
        // when a page of it is written back or cut off.
        let files: alloc::vec::Vec<Arc<Node>> = copy
            .inner
            .lock()
            .mappings
            .values()
            .filter_map(|m| match &m.backing {
                Backing::File { node, .. } => Some(node.clone()),
                _ => None,
            })
            .collect();
        for node in files {
            node.shared.add_mapper(&copy);
        }
        Some(copy)
    }

    /// Unmaps everything: the end of the process whose memory this is.
    pub fn clear(&self) {
        self.inner.lock().remove(0, USER_END);
    }

    /// Where the movable parts are.
    pub fn layout(&self) -> Layout {
        self.inner.lock().layout
    }

    /// A number no other address space of this boot has.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Makes this the address space of the running CPU.
    pub fn activate(&self) {
        self.inner.lock().table.activate();
    }

    /// Maps `len` bytes where `place` says. Returns the address.
    pub fn map(
        &self,
        place: Place,
        len: usize,
        perm: Perm,
        backing: Backing,
    ) -> Result<usize, Errno> {
        if len == 0 {
            return Err(Errno::EINVAL);
        }
        let len = align_up(len, PAGE_SIZE);
        let valid = |addr: usize| {
            addr.is_multiple_of(PAGE_SIZE)
                && addr >= MAP_MIN
                && addr.checked_add(len).is_some_and(|end| end <= USER_END)
        };
        let mut inner = self.inner.lock();
        let start = match place {
            Place::Fixed(addr) => {
                if !valid(addr) {
                    return Err(Errno::EINVAL);
                }
                inner.remove(addr, addr + len);
                addr
            }
            Place::FixedNoReplace(addr) => {
                if !valid(addr) {
                    return Err(Errno::EINVAL);
                }
                if !inner.is_free(addr, addr + len) {
                    return Err(Errno::EEXIST);
                }
                addr
            }
            Place::Hint(addr)
                if valid(align_down(addr, PAGE_SIZE))
                    && inner.is_free(
                        align_down(addr, PAGE_SIZE),
                        align_down(addr, PAGE_SIZE) + len,
                    ) =>
            {
                align_down(addr, PAGE_SIZE)
            }
            Place::Below(top) => inner.find_gap_below(top, len).ok_or(Errno::ENOMEM)?,
            Place::Hint(_) | Place::Any => inner.find_gap(len).ok_or(Errno::ENOMEM)?,
        };
        inner.mappings.insert(
            start,
            Mapping {
                end: start + len,
                perm,
                backing,
                inherit: Inherit::Copy,
            },
        );
        inner.merge(start);
        inner.merge(start + len);
        Ok(start)
    }

    /// Gives back the pages of `addr..addr + len` and keeps the mappings:
    /// the next access finds zeroes (`MADV_DONTNEED` on anonymous memory).
    pub fn discard(&self, addr: usize, len: usize) -> Result<(), Errno> {
        let end = check_range(addr, len)?;
        let mut inner = self.inner.lock();
        let Inner {
            table,
            mappings,
            hidden,
            ..
        } = &mut *inner;
        // Only anonymous memory forgets: a page of the program image must
        // come back with the image's contents, which a later fault does
        // by itself, so those pages are dropped as well.
        let mut at = addr;
        while at < end {
            let Some((start, m)) = mappings
                .range(..end)
                .rfind(|(s, m)| **s <= at && at < m.end)
                .map(|(s, m)| (*s, m.end))
            else {
                return Err(Errno::ENOMEM);
            };
            let _ = start;
            at = m;
        }
        table.unmap(addr, end, |_, pa| drop(Frame::from_raw(pa)));
        let gone: alloc::vec::Vec<usize> = hidden.range(addr..end).map(|(va, _)| *va).collect();
        for va in gone {
            hidden.remove(&va);
        }
        Ok(())
    }

    /// Says what the child of a `fork` gets of `addr..addr + len`.
    /// `EINVAL`, with nothing changed, if part of it is to be wiped and
    /// is not private memory: what others see as well is not wiped.
    pub fn set_inherit(&self, addr: usize, len: usize, inherit: Inherit) -> Result<(), Errno> {
        let end = check_range(addr, len)?;
        let mut inner = self.inner.lock();
        let mut at = addr;
        while at < end {
            let (_, m) = inner.find(at).ok_or(Errno::ENOMEM)?;
            if inherit == Inherit::Wipe && !matches!(m.backing, Backing::Anonymous) {
                return Err(Errno::EINVAL);
            }
            at = m.end;
        }
        inner.split(addr);
        inner.split(end);
        let starts: alloc::vec::Vec<usize> =
            inner.mappings.range(addr..end).map(|(s, _)| *s).collect();
        for start in &starts {
            if let Some(m) = inner.mappings.get_mut(start) {
                m.inherit = inherit;
            }
        }
        for start in starts {
            inner.merge(start);
        }
        inner.merge(end);
        Ok(())
    }

    /// Makes `addr..addr + len` zeroes for everybody who maps it, and
    /// gives its pages back (`MADV_REMOVE`). `EINVAL` for a file on a
    /// disk, whose blocks it would have to free.
    pub fn punch(&self, addr: usize, len: usize) -> Result<(), Errno> {
        let end = check_range(addr, len)?;
        let mut pieces = alloc::vec::Vec::new();
        {
            let inner = self.inner.lock();
            let mut at = addr;
            while at < end {
                let (start, m) = inner.find(at).ok_or(Errno::ENOMEM)?;
                let upto = m.end.min(end);
                match m.backing {
                    // What was asked for as shared, in a machine where
                    // there is nobody to share it with.
                    Backing::Anonymous => {}
                    Backing::Memory {
                        object,
                        offset,
                        shared: true,
                    } => pieces.push((object, offset + (at - start) as u64, upto - at)),
                    _ => return Err(Errno::EINVAL),
                }
                at = upto;
            }
        }
        for (object, offset, len) in pieces {
            object.zero(offset, len as u64);
        }
        self.discard(addr, len)
    }

    /// Whether all of `addr..addr + len` is mapped.
    pub fn is_mapped(&self, addr: usize, len: usize) -> bool {
        let Ok(end) = check_range(addr, len) else {
            return false;
        };
        let inner = self.inner.lock();
        let mut at = addr;
        while at < end {
            match inner.find(at) {
                Some((_, m)) => at = m.end,
                None => return false,
            }
        }
        true
    }

    /// `mremap`: changes the size of the mapping at `old`, moving it if it
    /// cannot grow in place and `may_move` allows. Returns its address.
    pub fn remap(
        &self,
        old: usize,
        old_len: usize,
        new_len: usize,
        may_move: bool,
        fixed: Option<usize>,
    ) -> Result<usize, Errno> {
        if !old.is_multiple_of(PAGE_SIZE) || new_len == 0 {
            return Err(Errno::EINVAL);
        }
        let (old_len, new_len) = (align_up(old_len, PAGE_SIZE), align_up(new_len, PAGE_SIZE));
        let old_end = old
            .checked_add(old_len)
            .filter(|e| *e <= USER_END)
            .ok_or(Errno::EINVAL)?;
        let mut inner = self.inner.lock();
        // The whole old range must be one piece, of memory or of a file.
        let (start, m) = inner.find(old).ok_or(Errno::EFAULT)?;
        if m.end < old_end {
            return Err(Errno::EFAULT);
        }
        let backing = m
            .backing
            .after(old - start)
            .resized(old_len, new_len)
            .ok_or(Errno::EFAULT)?;
        let like = Mapping {
            end: 0,
            perm: m.perm,
            backing,
            inherit: m.inherit,
        };
        if let Some(target) = fixed {
            if target % PAGE_SIZE != 0
                || target < MAP_MIN
                || target.checked_add(new_len).is_none_or(|e| e > USER_END)
            {
                return Err(Errno::EINVAL);
            }
            // The two ranges must not overlap.
            if target < old_end && old < target + new_len {
                return Err(Errno::EINVAL);
            }
            inner.remove(target, target + new_len);
            inner.relocate(old, old_len.min(new_len), target, new_len, like)?;
            if old_len > new_len {
                inner.remove(old + new_len, old_end);
            }
            return Ok(target);
        }
        if new_len <= old_len {
            if new_len < old_len {
                inner.remove(old + new_len, old_end);
            }
            return Ok(old);
        }
        // Growing: in place when what follows is free.
        if old + new_len <= USER_END && inner.is_free(old_end, old + new_len) {
            inner.split(old_end);
            inner.mappings.insert(
                old_end,
                Mapping {
                    end: old + new_len,
                    ..like.tail(old_len)
                },
            );
            inner.merge(old_end);
            inner.merge(old + new_len);
            return Ok(old);
        }
        if !may_move {
            return Err(Errno::ENOMEM);
        }
        let target = inner.find_gap(new_len).ok_or(Errno::ENOMEM)?;
        inner.relocate(old, old_len, target, new_len, like)?;
        Ok(target)
    }

    /// Removes every mapping in `addr..addr + len`.
    pub fn unmap(&self, addr: usize, len: usize) -> Result<(), Errno> {
        let end = check_range(addr, len)?;
        self.inner.lock().remove(addr, end);
        Ok(())
    }

    /// Changes the permissions of `addr..addr + len`, which must be mapped
    /// throughout.
    pub fn protect(&self, addr: usize, len: usize, perm: Perm) -> Result<(), Errno> {
        let end = check_range(addr, len)?;
        let mut inner = self.inner.lock();
        // Refuse before changing anything if part of the range is unmapped.
        let mut at = addr;
        while at < end {
            let (_, m) = inner.find(at).ok_or(Errno::ENOMEM)?;
            if perm.allows(Perm::W)
                && matches!(
                    m.backing,
                    Backing::File {
                        shared: true,
                        writable: false,
                        ..
                    }
                )
            {
                return Err(Errno::EACCES);
            }
            at = m.end;
        }
        inner.split(addr);
        inner.split(end);
        let Inner {
            table,
            mappings,
            hidden,
            shared,
            ..
        } = &mut *inner;
        // A page of a shared mapping becomes writable only through the
        // fault that tells the file it is about to change.
        let mut of_file = false;
        for (_, m) in mappings.range_mut(addr..end) {
            m.perm = perm;
            of_file |= matches!(m.backing, Backing::File { shared: true, .. });
        }
        match perm.prot() {
            // Until this address space shares frames with another (fork),
            // every page is its own and can take the new permissions as
            // they are. Shared pages stay read-only: the write fault makes
            // the private copy.
            Some(prot) if !*shared => table.protect(addr, end, prot),
            Some(prot) => {
                // Read-only first, also for memory shared on purpose:
                // its next write makes the page writable again, with
                // nothing copied.
                table.protect(addr, end, prot.without(Prot::WRITE));
                if perm.allows(Perm::W) && !of_file {
                    let mut va = addr;
                    while va < end {
                        if let Some((pa, _)) = table.translate(va)
                            && frames::refs(pa) == 1
                        {
                            table.protect(va, va + PAGE_SIZE, prot);
                        }
                        va += PAGE_SIZE;
                    }
                }
            }
            // No access: the pages leave the page table but keep their
            // contents, in case access is given back.
            None => table.unmap(addr, end, |va, pa| {
                hidden.insert(va, Frame::from_raw(pa));
            }),
        }
        inner.merge(addr);
        inner.merge(end);
        Ok(())
    }

    /// Sets where the heap starts: after the end of the program image at
    /// `addr`, past the gap the layout asks for.
    pub fn set_brk_start(&self, addr: usize) {
        let mut inner = self.inner.lock();
        inner.brk_start = align_up(addr, PAGE_SIZE) + inner.layout.brk_gap;
        inner.brk = inner.brk_start;
    }

    /// `brk`: moves the end of the heap to `new` if it can, and returns
    /// where the end is.
    pub fn brk(&self, new: usize) -> usize {
        let mut inner = self.inner.lock();
        let (start, old) = (inner.brk_start, inner.brk);
        if new < start || new > inner.layout.map_top {
            return old;
        }
        let (old_end, new_end) = (align_up(old, PAGE_SIZE), align_up(new, PAGE_SIZE));
        if new_end > old_end {
            if inner
                .mappings
                .range(..new_end)
                .next_back()
                .is_some_and(|(_, m)| m.end > old_end)
            {
                return old;
            }
            // The heap is not one mapping: the C library changes the
            // permissions of parts of it, which splits it. The new piece
            // joins what is before it when the two are alike.
            inner.mappings.insert(
                old_end,
                Mapping {
                    end: new_end,
                    perm: Perm::RW,
                    backing: Backing::Anonymous,
                    inherit: Inherit::Copy,
                },
            );
            inner.merge(old_end);
        } else if new_end < old_end {
            inner.remove(new_end, old_end);
        }
        inner.brk = new;
        new
    }

    /// Writes the list of mappings to the log: what a fatal fault and the
    /// state dump show.
    pub fn dump(&self) {
        let inner = self.inner.lock();
        for (start, m) in inner.mappings.iter() {
            crate::klog!(
                "  {:012x}-{:012x} perm {:03b} {}",
                start,
                m.end,
                m.perm.0,
                match m.backing {
                    Backing::Anonymous => "anonymous",
                    Backing::Payload { .. } => "image",
                    Backing::Shared(_) => "shared with the kernel",
                    Backing::File { .. } => "file",
                    Backing::Memory { .. } => "shared memory",
                }
            );
        }
        crate::klog!("  brk {:x}-{:x}", inner.brk_start, inner.brk);
    }

    /// Resolves a fault at `addr`: maps the page if the access is one the
    /// mapping allows. May sleep to read a page of a file, so the caller
    /// holds nothing that reading a file needs.
    pub fn handle_fault(&self, addr: usize, write: bool, exec: bool) -> Result<(), FaultError> {
        let mut fetched = None;
        // A mapping that changes while the page is read asks again; one
        // that keeps changing is somebody's race with itself.
        let mut tries = 0;
        while tries < 8 {
            tries += 1;
            let step = match self.fault(addr, write, exec, fetched.take()) {
                // The page cache holds the memory nobody had asked for:
                // now somebody has. For as long as it gives some back,
                // this is not a failure.
                Err(FaultError::OutOfMemory) if crate::fs::cache::reclaim() => {
                    tries -= 1;
                    continue;
                }
                other => other?,
            };
            match step {
                Step::Done => return Ok(()),
                Step::Fetch(node, offset, want) => {
                    let page = node.frame(offset, want).map_err(|_| FaultError::Io)?;
                    fetched = Some(Fetched {
                        node,
                        offset,
                        want,
                        page,
                    });
                }
            }
        }
        Err(FaultError::Io)
    }

    /// As [`AddressSpace::handle_fault`] for a caller that cannot sleep:
    /// a page that has to be read from a file is `Later`.
    pub fn handle_fault_now(&self, addr: usize, write: bool, exec: bool) -> Result<(), FaultError> {
        match self.fault(addr, write, exec, None)? {
            Step::Done => Ok(()),
            Step::Fetch(..) => Err(FaultError::Later),
        }
    }

    fn fault(
        &self,
        addr: usize,
        write: bool,
        exec: bool,
        fetched: Option<Fetched>,
    ) -> Result<Step, FaultError> {
        let mut inner = self.inner.lock();
        let (start, mapping) = inner.find(addr).ok_or(FaultError::Unmapped)?;
        let needed = if exec {
            Perm::X
        } else if write {
            Perm::W
        } else {
            Perm::R
        };
        let prot = mapping.perm.prot().ok_or(FaultError::Denied)?;
        if !mapping.perm.allows(needed) && !(needed == Perm::R && mapping.perm.0 != 0) {
            return Err(FaultError::Denied);
        }
        let page = align_down(addr, PAGE_SIZE);
        if let Some((pa, have)) = inner.table.translate(page) {
            if write
                && !have.contains(Prot::WRITE)
                && let Backing::File {
                    node,
                    offset,
                    len,
                    shared: true,
                    ..
                } = &mapping.backing
                && page - start < *len
            {
                // The file's own page, about to be written: the file
                // has to know first.
                let at = offset + (page - start) as u64;
                let Some(fetched) = fetched.filter(|f| {
                    Arc::ptr_eq(&f.node, node) && f.offset == at && f.want == Want::Write
                }) else {
                    return Ok(Step::Fetch(node.clone(), at, Want::Write));
                };
                let Mapped::Frame(frame) = fetched.page else {
                    return Err(FaultError::Io);
                };
                if frame.addr() == pa {
                    inner.table.protect(page, page + PAGE_SIZE, prot);
                } else {
                    // What was mapped is not the file's page any more.
                    let old = inner
                        .table
                        .replace(page, frame.into_raw(), prot)
                        .expect("page was mapped");
                    drop(Frame::from_raw(old));
                }
                return Ok(Step::Done);
            }
            if write && !have.contains(Prot::WRITE) {
                // A page shared with another address space, or made
                // read-only to find this write. Memory that is shared
                // on purpose is written where it is.
                if frames::refs(pa) == 1
                    || matches!(mapping.backing, Backing::Memory { shared: true, .. })
                {
                    inner.table.protect(page, page + PAGE_SIZE, prot);
                } else {
                    let copy = Frame::alloc().ok_or(FaultError::OutOfMemory)?;
                    jk_hal::frame::copy(copy.addr(), pa);
                    let old = inner
                        .table
                        .replace(page, copy.into_raw(), prot)
                        .expect("page was mapped");
                    drop(Frame::from_raw(old));
                }
            }
            // Otherwise another thread resolved the same fault first.
            return Ok(Step::Done);
        }
        let mut prot = prot;
        let frame = match inner.hidden.remove(&page) {
            Some(frame) => {
                if frame.refs() > 1 {
                    // Somebody else's as well: a write must fault.
                    prot = prot.without(Prot::WRITE);
                }
                frame
            }
            None if let Backing::File {
                node,
                offset,
                len,
                shared,
                ..
            } = &mapping.backing
                && page - start < *len =>
            {
                let off = page - start;
                let at = offset + off as u64;
                let want = match (*shared, write) {
                    (false, _) => Want::Private,
                    (true, false) => Want::Shared,
                    (true, true) => Want::Write,
                };
                let Some(fetched) = fetched
                    .filter(|f| Arc::ptr_eq(&f.node, node) && f.offset == at && f.want == want)
                else {
                    return Ok(Step::Fetch(node.clone(), at, want));
                };
                let whole = len - off >= PAGE_SIZE;
                match fetched.page {
                    // A shared mapping has the file's page whatever it
                    // does with it, writable once the file knows.
                    Mapped::Frame(frame) if *shared => {
                        inner.shared = true;
                        if !write {
                            prot = prot.without(Prot::WRITE);
                        }
                        frame
                    }
                    // Zeros to read, where the file could not be given
                    // a page: a write asks again.
                    Mapped::Hole if *shared => {
                        inner.shared = true;
                        prot = prot.without(Prot::WRITE);
                        Frame::alloc().ok_or(FaultError::OutOfMemory)?
                    }
                    // The cache's own frame, for as long as it is only
                    // read. Not the page where the file's part of the
                    // mapping ends: what follows there is zeroes, not
                    // the file.
                    Mapped::Frame(frame) if whole && !write => {
                        inner.shared = true;
                        prot = prot.without(Prot::WRITE);
                        frame
                    }
                    Mapped::Frame(frame) => {
                        let copy = Frame::alloc().ok_or(FaultError::OutOfMemory)?;
                        jk_hal::frame::write_from_phys(
                            copy.addr(),
                            0,
                            frame.addr(),
                            (len - off).min(PAGE_SIZE),
                        );
                        copy
                    }
                    Mapped::Hole => Frame::alloc().ok_or(FaultError::OutOfMemory)?,
                    // As on Linux: the mapping reaches further than
                    // the file, and there is nothing there to have.
                    Mapped::PastEnd => return Err(FaultError::Io),
                }
            }
            None if let Backing::Memory {
                object,
                offset,
                shared,
            } = &mapping.backing =>
            {
                let index = (offset + (page - start) as u64) / PAGE_SIZE as u64;
                let found = object
                    .page(index, *shared)
                    .map_err(|_| FaultError::OutOfMemory)?;
                match found {
                    Some(frame) if *shared => frame,
                    // A private mapping starts from what the object has
                    // now and goes its own way.
                    Some(frame) => {
                        let copy = Frame::alloc().ok_or(FaultError::OutOfMemory)?;
                        jk_hal::frame::copy(copy.addr(), frame.addr());
                        copy
                    }
                    None if index < object.size().div_ceil(PAGE_SIZE as u64) => {
                        Frame::alloc().ok_or(FaultError::OutOfMemory)?
                    }
                    // Past the end of the object, as past the end of a file.
                    None => return Err(FaultError::Io),
                }
            }
            None if let Backing::Shared(pa) = mapping.backing
                && page == start =>
            {
                // Read-only in the page table whatever the mapping allows,
                // so that a write faults and gets its own copy.
                let frame = Frame::share(pa);
                return match inner
                    .table
                    .map(page, frame.addr(), prot.without(Prot::WRITE))
                {
                    Ok(()) => {
                        let _ = frame.into_raw();
                        Ok(Step::Done)
                    }
                    Err(MapError::NoMemory) => Err(FaultError::OutOfMemory),
                    Err(e) => unreachable!("mapping a faulting page failed: {e:?}"),
                };
            }
            None => {
                let frame = Frame::alloc().ok_or(FaultError::OutOfMemory)?;
                if let Backing::Payload { addr: src, len } = mapping.backing {
                    let off = page - start;
                    if off < len {
                        let n = (len - off).min(PAGE_SIZE);
                        jk_hal::frame::write_from_phys(
                            frame.addr(),
                            0,
                            PhysAddr(src.0 + off as u64),
                            n,
                        );
                    }
                }
                frame
            }
        };
        match inner.table.map(page, frame.addr(), prot) {
            Ok(()) => {
                // The page table entry now owns the reference.
                let _ = frame.into_raw();
                Ok(Step::Done)
            }
            Err(MapError::NoMemory) => Err(FaultError::OutOfMemory),
            Err(e) => unreachable!("mapping a faulting page failed: {e:?}"),
        }
    }

    /// Takes away the right to write to the pages `pages` of `file`, by
    /// index, wherever a shared mapping gives it: the file is about to
    /// write them back, and has to hear of the next change.
    pub fn protect_file(&self, file: &Shared, pages: &[u32]) {
        let mut inner = self.inner.lock();
        let Inner {
            table, mappings, ..
        } = &mut *inner;
        for (start, m) in mappings.iter() {
            let Backing::File {
                node,
                offset,
                len,
                shared: true,
                ..
            } = &m.backing
            else {
                continue;
            };
            if !core::ptr::eq(Arc::as_ptr(&node.shared), file) {
                continue;
            }
            let span = (*len).min(m.end - start) as u64;
            for index in pages {
                let at = u64::from(*index) * PAGE_SIZE as u64;
                if at < *offset || at - offset >= span {
                    continue;
                }
                let va = start + (at - offset) as usize;
                if let Some((_, have)) = table.translate(va)
                    && have.contains(Prot::WRITE)
                {
                    table.protect(va, va + PAGE_SIZE, have.without(Prot::WRITE));
                }
            }
        }
    }

    /// Takes the pages of `file` from page `from` on out of every mapping
    /// of it: the file ends before them now.
    pub fn cut_file(&self, file: &Shared, from: u64) {
        let mut inner = self.inner.lock();
        let Inner {
            table,
            mappings,
            hidden,
            ..
        } = &mut *inner;
        for (start, m) in mappings.iter() {
            let Backing::File {
                node, offset, len, ..
            } = &m.backing
            else {
                continue;
            };
            if !core::ptr::eq(Arc::as_ptr(&node.shared), file) {
                continue;
            }
            let span = (*len).min(m.end - start);
            let skip = (from * PAGE_SIZE as u64).saturating_sub(*offset);
            if skip >= span as u64 {
                continue;
            }
            let (first, last) = (start + skip as usize, start + align_up(span, PAGE_SIZE));
            table.unmap(first, last, |_, pa| drop(Frame::from_raw(pa)));
            let gone: alloc::vec::Vec<usize> =
                hidden.range(first..last).map(|(va, _)| *va).collect();
            for va in gone {
                hidden.remove(&va);
            }
        }
    }

    /// What tells the futex at `addr` from every other: this address
    /// space and the address or, in memory that is shared, the memory
    /// and the place in it, so that two processes that map it at
    /// different addresses wait on and wake the same one.
    pub fn futex_key(&self, addr: usize) -> (u64, u64) {
        let inner = self.inner.lock();
        match inner.find(addr) {
            Some((
                start,
                Mapping {
                    backing:
                        Backing::Memory {
                            object,
                            offset,
                            shared: true,
                        },
                    ..
                },
            )) => (object.id(), offset + (addr - start) as u64),
            Some((
                start,
                Mapping {
                    backing:
                        Backing::File {
                            node,
                            offset,
                            shared: true,
                            ..
                        },
                    ..
                },
            )) => (
                // The address of what the file's mappers share: a kernel
                // address, which no counter reaches.
                Arc::as_ptr(&node.shared) as u64,
                offset + (addr - start) as u64,
            ),
            _ => (self.id, addr as u64),
        }
    }

    /// The files that shared mappings in `addr..addr + len` write to.
    /// `ENOMEM` if part of the range is not mapped.
    pub fn shared_files(
        &self,
        addr: usize,
        len: usize,
    ) -> Result<alloc::vec::Vec<Arc<Node>>, Errno> {
        let end = check_range(addr, len)?;
        let inner = self.inner.lock();
        let mut files: alloc::vec::Vec<Arc<Node>> = alloc::vec::Vec::new();
        let mut at = addr;
        while at < end {
            let (_, m) = inner.find(at).ok_or(Errno::ENOMEM)?;
            if let Backing::File {
                node, shared: true, ..
            } = &m.backing
                && !files.iter().any(|known| Arc::ptr_eq(known, node))
            {
                files.push(node.clone());
            }
            at = m.end;
        }
        Ok(files)
    }

    /// Writes `data` at `addr` whether or not this address space is the
    /// active one: how the kernel builds a new program's stack.
    pub fn write(&self, addr: usize, data: &[u8]) -> Result<(), Errno> {
        let mut done = 0;
        while done < data.len() {
            let va = addr + done;
            let page = align_down(va, PAGE_SIZE);
            let n = (PAGE_SIZE - (va - page)).min(data.len() - done);
            self.handle_fault(va, true, false)
                .map_err(|_| Errno::EFAULT)?;
            let inner = self.inner.lock();
            let (pa, _) = inner.table.translate(page).ok_or(Errno::EFAULT)?;
            jk_hal::frame::write(pa, va - page, &data[done..done + n]);
            done += n;
        }
        Ok(())
    }

    /// `(mappings, bytes mapped)`, for the state dump.
    pub fn stats(&self) -> (usize, usize) {
        let inner = self.inner.lock();
        (
            inner.mappings.len(),
            inner.mappings.iter().map(|(s, m)| m.end - s).sum(),
        )
    }
}

fn check_range(addr: usize, len: usize) -> Result<usize, Errno> {
    if !addr.is_multiple_of(PAGE_SIZE) || len == 0 {
        return Err(Errno::EINVAL);
    }
    let end = addr
        .checked_add(align_up(len, PAGE_SIZE))
        .ok_or(Errno::EINVAL)?;
    if end > USER_END {
        Err(Errno::EINVAL)
    } else {
        Ok(end)
    }
}

impl Inner {
    /// Whether nothing is mapped in `start..end`.
    fn is_free(&self, start: usize, end: usize) -> bool {
        self.mappings
            .range(..end)
            .next_back()
            .is_none_or(|(_, m)| m.end <= start)
    }

    /// Moves the pages of `old..old + len` to `new` and maps `new_len`
    /// bytes there, as `like` in all but where it ends. The target range
    /// must be free.
    fn relocate(
        &mut self,
        old: usize,
        len: usize,
        new: usize,
        new_len: usize,
        like: Mapping,
    ) -> Result<(), Errno> {
        self.split(old);
        self.split(old + len);
        let moved: alloc::vec::Vec<usize> = self
            .mappings
            .range(old..old + len)
            .map(|(s, _)| *s)
            .collect();
        for s in moved {
            self.mappings.remove(&s);
        }
        let perm = like.perm;
        self.mappings.insert(
            new,
            Mapping {
                end: new + new_len,
                ..like
            },
        );
        let mut pages = alloc::vec::Vec::new();
        self.table
            .unmap(old, old + len, |va, pa| pages.push((va, pa)));
        let prot = perm.prot();
        for (va, pa) in pages {
            let frame = Frame::from_raw(pa);
            let to = new + (va - old);
            // A frame that is somebody else's as well, the page cache's
            // or another address space's, stays read-only: a write must
            // fault to get its own.
            let prot = prot.map(|prot| {
                if frame.refs() > 1 {
                    prot.without(Prot::WRITE)
                } else {
                    prot
                }
            });
            match prot {
                Some(prot) => match self.table.map(to, frame.addr(), prot) {
                    Ok(()) => {
                        let _ = frame.into_raw();
                    }
                    // The page is lost to the program; the range reads as
                    // zeroes there. Report it rather than hide it.
                    Err(_) => return Err(Errno::ENOMEM),
                },
                None => {
                    self.hidden.insert(to, frame);
                }
            }
        }
        let hidden: alloc::vec::Vec<usize> = self
            .hidden
            .range(old..old + len)
            .map(|(va, _)| *va)
            .collect();
        for va in hidden {
            if let Some(frame) = self.hidden.remove(&va) {
                self.hidden.insert(new + (va - old), frame);
            }
        }
        self.merge(new);
        self.merge(new + new_len);
        Ok(())
    }

    /// The mapping that covers `addr`, with its start.
    fn find(&self, addr: usize) -> Option<(usize, Mapping)> {
        self.mappings
            .range(..=addr)
            .next_back()
            .filter(|(_, m)| addr < m.end)
            .map(|(s, m)| (*s, m.clone()))
    }

    /// Splits the mapping that spans `at`, if any, so that `at` is a boundary.
    fn split(&mut self, at: usize) {
        if let Some((start, m)) = self.find(at)
            && start < at
        {
            self.mappings.insert(at, m.tail(at - start));
            self.mappings
                .get_mut(&start)
                .expect("mapping found above")
                .end = at;
        }
    }

    /// Joins the mapping that starts at `at` with the one that ends there
    /// when they have the same permissions and are both anonymous, or one
    /// file where the first leaves off, so that a program that maps or
    /// protects page by page does not leave one mapping per page behind.
    fn merge(&mut self, at: usize) {
        let Some(next) = self.mappings.get(&at).cloned() else {
            return;
        };
        let Some((start, prev)) = self.mappings.range_mut(..at).next_back() else {
            return;
        };
        if prev.end == at
            && prev.perm == next.perm
            && prev.inherit == next.inherit
            && prev.backing.continues(at - *start, &next.backing)
        {
            if let (Backing::File { len, .. }, Backing::File { len: more, .. }) =
                (&mut prev.backing, &next.backing)
            {
                *len += *more;
            }
            prev.end = next.end;
            self.mappings.remove(&at);
        }
    }

    /// Removes the mappings and pages of `start..end`.
    fn remove(&mut self, start: usize, end: usize) {
        self.split(start);
        self.split(end);
        let gone: alloc::vec::Vec<usize> =
            self.mappings.range(start..end).map(|(s, _)| *s).collect();
        if gone.is_empty() {
            return;
        }
        for s in gone {
            self.mappings.remove(&s);
        }
        self.table
            .unmap(start, end, |_, pa| drop(Frame::from_raw(pa)));
        let hidden: alloc::vec::Vec<usize> =
            self.hidden.range(start..end).map(|(va, _)| *va).collect();
        for va in hidden {
            self.hidden.remove(&va);
        }
    }

    /// The highest free range of `len` bytes below the top of the area
    /// automatic placement uses.
    fn find_gap(&self, len: usize) -> Option<usize> {
        let start = self.find_gap_below(self.layout.map_top, len)?;
        (start >= align_up(self.brk, PAGE_SIZE)).then_some(start)
    }

    fn find_gap_below(&self, top: usize, len: usize) -> Option<usize> {
        let mut top = top;
        for (&start, m) in self.mappings.range(..top).rev() {
            if m.end <= top && top - m.end >= len {
                break;
            }
            top = top.min(start);
        }
        let start = top.checked_sub(len)?;
        (start >= MAP_MIN).then_some(start)
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Give back every frame the page table still references; the table
        // itself frees its own pages when it is dropped after this.
        self.table
            .unmap(0, USER_END, |_, pa| drop(Frame::from_raw(pa)));
    }
}
