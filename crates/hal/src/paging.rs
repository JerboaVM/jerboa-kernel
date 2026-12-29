//! Page tables.
//!
//! Both architectures use four levels of 512 entries over 4 KiB pages, so the
//! walk is shared and only the encoding of an entry is per architecture
//! (`arch::pte_*`). Level 0 holds the 4 KiB leaves; level 3 is the root.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::addr::{MMIO_BASE, PAGE_SIZE, PhysAddr, USER_END, align_down, align_up};
#[cfg(not(target_family = "wasm"))]
use crate::sync::SpinLock;
use crate::{arch, boot, upcall};

/// What a mapping allows. Combine with `|`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Prot(u8);

impl Prot {
    pub const READ: Prot = Prot(1);
    pub const WRITE: Prot = Prot(2);
    pub const EXEC: Prot = Prot(4);
    /// Reachable from user mode.
    pub const USER: Prot = Prot(8);
    /// Device registers: uncached, never speculated.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) const DEVICE: Prot = Prot(16);

    /// Whether every permission of `other` is in `self`.
    pub const fn contains(self, other: Prot) -> bool {
        self.0 & other.0 == other.0
    }

    /// `self` without the permissions of `other`.
    pub const fn without(self, other: Prot) -> Prot {
        Prot(self.0 & !other.0)
    }
}

impl core::ops::BitOr for Prot {
    type Output = Prot;
    fn bitor(self, rhs: Prot) -> Prot {
        Prot(self.0 | rhs.0)
    }
}

/// Why a mapping could not be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapError {
    /// No frame for a page table.
    NoMemory,
    /// The address is already mapped.
    AlreadyMapped,
    /// The address is not page aligned or not a user address.
    BadAddress,
}

const fn index(va: usize, level: usize) -> usize {
    (va >> (12 + 9 * level)) & 511
}

const fn span(level: usize) -> usize {
    1 << (12 + 9 * level)
}

/// The table at physical address `pa`.
///
/// # Safety
/// `pa` must be a page table reachable only by the caller (through the lock
/// or the `&mut` that guards its root) for as long as the reference lives.
unsafe fn table<'a>(pa: u64) -> &'a mut [u64; 512] {
    // SAFETY: page tables live in RAM, which the direct map covers.
    unsafe { &mut *PhysAddr(pa).as_ptr::<[u64; 512]>() }
}

fn alloc_table() -> Option<u64> {
    let pa = if boot::kernel_owns_memory() {
        upcall::jk_frame_alloc(0)
    } else {
        boot::early_alloc(1)
    };
    pa.map(|p| p.0)
}

/// Finds the entry for `va` at `level`, creating the tables above it when
/// `create` is set. Returns `None` when a table is missing (or cannot be
/// allocated), or when a larger mapping already covers `va`.
///
/// # Safety
/// The caller must have exclusive access to the tables under `root`.
unsafe fn entry<'a>(
    root: u64,
    va: usize,
    level: usize,
    create: bool,
    user: bool,
) -> Option<&'a mut u64> {
    let mut at = root;
    for l in (level + 1..4).rev() {
        // SAFETY: `at` is a table under `root`; exclusivity is the caller's.
        let e = unsafe { &mut table(at)[index(va, l)] };
        if !arch::pte_present(*e) {
            if !create {
                return None;
            }
            let child = alloc_table()?;
            arch::pte_barrier();
            *e = arch::pte_table(child, user);
        } else if arch::pte_is_leaf(*e, l) {
            return None;
        }
        at = arch::pte_addr(*e);
    }
    // SAFETY: as above.
    Some(unsafe { &mut table(at)[index(va, level)] })
}

// ---------------------------------------------------------------- kernel

static KERNEL_ROOT: AtomicU64 = AtomicU64::new(0);
#[cfg(not(target_family = "wasm"))]
static KERNEL_LOCK: SpinLock<()> = SpinLock::new(());
static MMIO_NEXT: AtomicUsize = AtomicUsize::new(MMIO_BASE);

/// Physical address of the kernel's root table.
pub(crate) fn kernel_root() -> u64 {
    KERNEL_ROOT.load(Ordering::Acquire)
}

/// Creates the kernel's root table. Boot only.
pub(crate) fn init_kernel_root() -> u64 {
    let root = alloc_table().expect("no memory for the kernel page table");
    KERNEL_ROOT.store(root, Ordering::Release);
    root
}

/// Maps `len` bytes at `va` to `pa` in the kernel's tables, with 2 MiB and
/// 1 GiB mappings where alignment and `large` allow.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn kernel_map(va: usize, pa: u64, len: usize, prot: Prot, large: bool) {
    let _guard = KERNEL_LOCK.lock();
    let root = kernel_root();
    let (mut va, mut pa, end) = (va, pa, va + len);
    while va < end {
        let level = (1..=arch::max_leaf_level())
            .rev()
            .find(|&l| {
                large
                    && va % span(l) == 0
                    && (pa as usize).is_multiple_of(span(l))
                    && end - va >= span(l)
            })
            .unwrap_or(0);
        // SAFETY: the kernel tables are only changed under `KERNEL_LOCK`.
        let e = unsafe { entry(root, va, level, true, false) }
            .expect("no memory for kernel page tables");
        assert!(
            !arch::pte_present(*e),
            "kernel address {va:#x} mapped twice"
        );
        *e = arch::pte_leaf(pa, prot, level);
        va += span(level);
        pa += span(level) as u64;
    }
    arch::pte_publish();
}

/// Makes sure the root entry covering `va` exists, so that every user root
/// created later shares it (x86 copies the kernel half of the root).
#[cfg(target_arch = "x86_64")]
pub(crate) fn kernel_reserve_root_entry(va: usize) {
    let _guard = KERNEL_LOCK.lock();
    // SAFETY: under `KERNEL_LOCK`.
    unsafe { entry(kernel_root(), va, 2, true, false) }.expect("no memory for kernel page tables");
}

/// Device registers mapped in kernel space.
pub struct Mmio {
    base: usize,
    len: usize,
}

impl Mmio {
    /// Maps `len` bytes of device registers at `pa`. The range must not be RAM.
    pub fn map(pa: PhysAddr, len: usize) -> Mmio {
        let start = align_down(pa.0 as usize, PAGE_SIZE);
        let size = align_up(pa.0 as usize + len, PAGE_SIZE) - start;
        assert!(
            !arch::is_ram(start as u64, (start + size) as u64),
            "refusing to map RAM as a device"
        );
        // On WebAssembly device registers are not memory: every access is
        // a call to the host, which takes the device's own address.
        #[cfg(target_family = "wasm")]
        let va = {
            let _ = (size, &MMIO_NEXT);
            start
        };
        // A guard page between mappings turns an overrun into a fault.
        #[cfg(not(target_family = "wasm"))]
        let va = {
            let va = MMIO_NEXT.fetch_add(size + PAGE_SIZE, Ordering::Relaxed);
            kernel_map(
                va,
                start as u64,
                size,
                Prot::READ | Prot::WRITE | Prot::DEVICE,
                false,
            );
            va
        };
        Mmio {
            base: va + (pa.0 as usize - start),
            len,
        }
    }

    /// Virtual address of the first register.
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn base(&self) -> usize {
        self.base
    }

    fn at<T>(&self, off: usize) -> *mut T {
        assert!(
            off.is_multiple_of(core::mem::size_of::<T>())
                && off + core::mem::size_of::<T>() <= self.len,
            "MMIO access out of range"
        );
        (self.base + off) as *mut T
    }

    /// Reads a register.
    pub fn read<T: MmioValue>(&self, off: usize) -> T {
        // SAFETY: `at` checked the offset; the mapping lives as long as `self`.
        unsafe { T::read(self.at::<T>(off)) }
    }

    /// Writes a register.
    pub fn write<T: MmioValue>(&self, off: usize, value: T) {
        // SAFETY: as in `read`.
        unsafe { T::write(self.at::<T>(off), value) }
    }
}

// SAFETY: the registers are device state; concurrent access is the driver's
// concern and cannot break memory safety.
unsafe impl Send for Mmio {}
// SAFETY: as above.
unsafe impl Sync for Mmio {}

/// The integer widths a device register can have.
///
/// The accesses go through the architecture's own load and store routines:
/// a hypervisor emulates a device access by decoding the instruction that
/// trapped, and only the plainest addressing forms can be decoded.
pub trait MmioValue: Copy + sealed::Sealed {
    #[doc(hidden)]
    unsafe fn read(ptr: *const Self) -> Self;
    #[doc(hidden)]
    unsafe fn write(ptr: *mut Self, value: Self);
}

macro_rules! mmio_value {
    ($ty:ty, $read:ident, $write:ident) => {
        impl sealed::Sealed for $ty {}
        impl MmioValue for $ty {
            unsafe fn read(ptr: *const Self) -> Self {
                // SAFETY: the caller passes a mapped register.
                unsafe { arch::$read(ptr) }
            }
            unsafe fn write(ptr: *mut Self, value: Self) {
                // SAFETY: the caller passes a mapped register.
                unsafe { arch::$write(ptr, value) }
            }
        }
    };
}
mmio_value!(u8, mmio_read8, mmio_write8);
mmio_value!(u16, mmio_read16, mmio_write16);
mmio_value!(u32, mmio_read32, mmio_write32);
mmio_value!(u64, mmio_read64, mmio_write64);
mod sealed {
    pub trait Sealed {}
}

// ------------------------------------------------------------------ user

const BATCH: usize = 64;

/// Changed pages waiting for a TLB flush.
struct Batch {
    items: [(usize, Option<PhysAddr>); BATCH],
    len: usize,
}

impl Batch {
    fn flush(&mut self, after: &mut dyn FnMut(usize, PhysAddr)) {
        let items = &self.items[..self.len];
        match items.len() {
            0 => return,
            1..=8 => items.iter().for_each(|&(va, _)| arch::tlb_flush_page(va)),
            _ => arch::tlb_flush_all(),
        }
        for &(va, pa) in items {
            if let Some(pa) = pa {
                after(va, pa);
            }
        }
        self.len = 0;
    }
}

/// The page table of an address space: the user half only. The kernel half
/// is the same in every address space.
pub struct PageTable {
    root: u64,
}

/// Before a user page becomes executable: what the kernel wrote into
/// its frame must be what the CPU fetches (see `arch::sync_icache`).
fn exec_sync(pa: u64, prot: Prot) {
    if prot.contains(Prot::EXEC) {
        arch::sync_icache(pa);
    }
}

fn user_page(va: usize) -> Result<(), MapError> {
    if va.is_multiple_of(PAGE_SIZE) && va < USER_END {
        Ok(())
    } else {
        Err(MapError::BadAddress)
    }
}

impl PageTable {
    /// An empty user address space.
    pub fn new() -> Option<Self> {
        let root = alloc_table()?;
        // SAFETY: `root` is a fresh table nobody else has; the kernel root is
        // only read, and its top-level entries never change after boot.
        unsafe { arch::init_user_root(table(root), table(kernel_root())) };
        Some(Self { root })
    }

    /// Maps the page at `va` to frame `pa`.
    pub fn map(&mut self, va: usize, pa: PhysAddr, prot: Prot) -> Result<(), MapError> {
        user_page(va)?;
        // SAFETY: `&mut self` gives exclusive access to this address space.
        let e = unsafe { entry(self.root, va, 0, true, true) }.ok_or(MapError::NoMemory)?;
        if arch::pte_present(*e) {
            return Err(MapError::AlreadyMapped);
        }
        exec_sync(pa.0, prot);
        *e = arch::pte_leaf(pa.0, prot | Prot::USER, 0);
        arch::pte_publish();
        Ok(())
    }

    /// The frame and permissions `va` is mapped with.
    pub fn translate(&self, va: usize) -> Option<(PhysAddr, Prot)> {
        // SAFETY: nothing is modified, and `&self` excludes writers.
        let e = unsafe { entry(self.root, align_down(va, PAGE_SIZE), 0, false, true) }?;
        arch::pte_present(*e).then(|| (PhysAddr(arch::pte_addr(*e)), arch::pte_prot(*e)))
    }

    /// Changes one mapped page to frame `pa` with `prot`, and returns the
    /// frame it had. `None` (and no change) when the page is not mapped.
    pub fn replace(&mut self, va: usize, pa: PhysAddr, prot: Prot) -> Option<PhysAddr> {
        user_page(va).ok()?;
        // SAFETY: `&mut self`.
        let e = unsafe { entry(self.root, va, 0, false, true) }?;
        if !arch::pte_present(*e) {
            return None;
        }
        let old = PhysAddr(arch::pte_addr(*e));
        // Clear and flush before the new entry goes in, so no CPU can use
        // the two translations at once.
        *e = 0;
        arch::tlb_flush_page(va);
        exec_sync(pa.0, prot);
        *e = arch::pte_leaf(pa.0, prot | Prot::USER, 0);
        arch::pte_publish();
        Some(old)
    }

    /// Unmaps every page in `start..end`, calling `unmapped(va, frame)` for
    /// each one that was mapped, after the TLBs no longer hold it.
    ///
    /// A last-level table left with no entries goes too: kept, it would
    /// hold a frame in every 2 MiB of memory a program once mapped, and
    /// no block that large would be free to give back to the host.
    pub fn unmap(&mut self, start: usize, end: usize, mut unmapped: impl FnMut(usize, PhysAddr)) {
        self.walk(
            start,
            end,
            &mut |e| {
                let pa = PhysAddr(arch::pte_addr(*e));
                *e = 0;
                Some(pa)
            },
            &mut unmapped,
        );
        self.prune(start, end);
    }

    /// Frees the last-level tables of `start..end` that map nothing.
    fn prune(&mut self, start: usize, end: usize) {
        let (start, end) = (
            align_down(start, PAGE_SIZE),
            align_up(end.min(USER_END), PAGE_SIZE),
        );
        if start >= end {
            return;
        }
        let mut empty = Tables {
            pa: [0; PRUNE_BATCH],
            len: 0,
        };
        // SAFETY: `&mut self` gives exclusive access to these tables.
        unsafe { prune_level(self.root, 3, start, end, &mut empty) };
        empty.free();
    }

    /// Changes the permissions of every mapped page in `start..end`.
    pub fn protect(&mut self, start: usize, end: usize, prot: Prot) {
        self.walk(
            start,
            end,
            &mut |e| {
                let pa = arch::pte_addr(*e);
                if !arch::pte_prot(*e).contains(Prot::EXEC) {
                    exec_sync(pa, prot);
                }
                *e = arch::pte_leaf(pa, prot | Prot::USER, 0);
                None
            },
            &mut |_, _| {},
        );
    }

    /// Calls `each(va, frame, prot)` for every mapped page in `start..end`
    /// and gives the page the permissions it returns, when it returns any:
    /// how an address space is copied, page by page, into another.
    pub fn update(
        &mut self,
        start: usize,
        end: usize,
        each: &mut dyn FnMut(usize, PhysAddr, Prot) -> Option<Prot>,
    ) {
        let (start, end) = (
            align_down(start, PAGE_SIZE),
            align_up(end.min(USER_END), PAGE_SIZE),
        );
        if start >= end {
            return;
        }
        let mut changed = false;
        // SAFETY: `&mut self` gives exclusive access to these tables.
        unsafe {
            walk_level(self.root, 3, start, end, &mut |va, e| {
                let pa = PhysAddr(arch::pte_addr(*e));
                let was = arch::pte_prot(*e);
                if let Some(prot) = each(va, pa, was) {
                    if !was.contains(Prot::EXEC) {
                        exec_sync(pa.0, prot);
                    }
                    *e = arch::pte_leaf(pa.0, prot | Prot::USER, 0);
                    changed = true;
                }
            });
        }
        if changed {
            arch::tlb_flush_all();
        }
    }

    /// Applies `change` to every present leaf entry in `start..end`, skipping
    /// absent tables whole. The frames `change` returns are reported through
    /// `after`, but only once the TLBs have been flushed: a frame must not
    /// be reused while a CPU can still reach it.
    fn walk(
        &mut self,
        start: usize,
        end: usize,
        change: &mut dyn FnMut(&mut u64) -> Option<PhysAddr>,
        after: &mut dyn FnMut(usize, PhysAddr),
    ) {
        let (start, end) = (
            align_down(start, PAGE_SIZE),
            align_up(end.min(USER_END), PAGE_SIZE),
        );
        if start >= end {
            return;
        }
        let mut batch = Batch {
            items: [(0, None); BATCH],
            len: 0,
        };
        // SAFETY: `&mut self` gives exclusive access to these tables.
        unsafe {
            walk_level(self.root, 3, start, end, &mut |va, e| {
                batch.items[batch.len] = (va, change(e));
                batch.len += 1;
                if batch.len == BATCH {
                    batch.flush(after);
                }
            });
        }
        batch.flush(after);
    }

    /// Makes this the address space of the running CPU.
    pub fn activate(&self) {
        arch::activate_user(self.root);
    }
}

/// Makes the running CPU use no user address space. A CPU must not keep a
/// user address space active after its last thread leaves it.
pub fn activate_kernel_only() {
    arch::activate_kernel_only();
}

/// Visits the present leaf entries of `start..end` under `table_pa`.
///
/// # Safety
/// The caller must have exclusive access to the tables under `table_pa`.
unsafe fn walk_level(
    table_pa: u64,
    level: usize,
    start: usize,
    end: usize,
    f: &mut dyn FnMut(usize, &mut u64),
) {
    let mut va = start;
    while va < end {
        let next = (align_down(va, span(level)) + span(level)).min(end);
        // SAFETY: exclusivity is the caller's; `table_pa` is a table of it.
        let e = unsafe { &mut table(table_pa)[index(va, level)] };
        if arch::pte_present(*e) {
            if level == 0 {
                f(va, e);
            } else if !arch::pte_is_leaf(*e, level) {
                // SAFETY: as above, one level down.
                unsafe { walk_level(arch::pte_addr(*e), level - 1, va, next, f) };
            }
        }
        va = next;
    }
}

/// Tables taken out of the tree, to free once no CPU can walk them.
const PRUNE_BATCH: usize = 64;

struct Tables {
    pa: [u64; PRUNE_BATCH],
    len: usize,
}

impl Tables {
    fn push(&mut self, pa: u64) {
        if self.len == PRUNE_BATCH {
            self.free();
        }
        self.pa[self.len] = pa;
        self.len += 1;
    }

    /// Frees the tables once every CPU has forgotten them: a CPU caches
    /// the tables of a walk as it caches its result.
    fn free(&mut self) {
        if self.len == 0 {
            return;
        }
        arch::tlb_flush_all();
        for &pa in &self.pa[..self.len] {
            upcall::jk_frame_free(PhysAddr(pa), 0);
        }
        self.len = 0;
    }
}

/// Takes the empty last-level tables of `start..end` under `table_pa` out
/// of the tree and into `empty`.
///
/// # Safety
/// The caller must have exclusive access to the tables under `table_pa`.
unsafe fn prune_level(table_pa: u64, level: usize, start: usize, end: usize, empty: &mut Tables) {
    let mut va = start;
    while va < end {
        let next = (align_down(va, span(level)) + span(level)).min(end);
        // SAFETY: exclusivity is the caller's; `table_pa` is a table of it.
        let e = unsafe { &mut table(table_pa)[index(va, level)] };
        if arch::pte_present(*e) && !arch::pte_is_leaf(*e, level) {
            let below = arch::pte_addr(*e);
            if level > 1 {
                // SAFETY: as above, one level down.
                unsafe { prune_level(below, level - 1, va, next, empty) };
            } else if unsafe { table(below) }.iter().all(|&x| x == 0) {
                // SAFETY (the condition): as above; the table is only read.
                *e = 0;
                empty.push(below);
            }
        }
        va = next;
    }
}

/// Frees the tables under `table_pa` (not the frames they map).
///
/// # Safety
/// Nothing may use the tables any more.
unsafe fn free_tables(table_pa: u64, level: usize, entries: usize) {
    if level > 0 {
        for i in 0..entries {
            // SAFETY: the caller owns the tables.
            let e = unsafe { table(table_pa)[i] };
            if arch::pte_present(e) && !arch::pte_is_leaf(e, level) {
                // SAFETY: as above, one level down.
                unsafe { free_tables(arch::pte_addr(e), level - 1, 512) };
            }
        }
    }
    upcall::jk_frame_free(PhysAddr(table_pa), 0);
}

impl Drop for PageTable {
    fn drop(&mut self) {
        // SAFETY: the address space is going away; the kernel deactivated it
        // on every CPU before dropping it. Only the user part of the root is
        // walked: the kernel half belongs to the kernel root.
        unsafe { free_tables(self.root, 3, arch::USER_ROOT_ENTRIES) };
    }
}
