//! What the hardware layer learned at boot and hands to the kernel.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::addr::{PAGE_SIZE, PhysAddr, align_down, align_up};

/// Most separate RAM ranges a machine may describe.
pub const MAX_REGIONS: usize = 32;

/// A range of physical memory, page aligned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Region {
    pub start: u64,
    pub end: u64,
}

impl Region {
    /// Bytes in the range.
    pub fn len(&self) -> u64 {
        self.end - self.start
    }

    /// Whether the range holds nothing.
    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }
}

/// A fixed list of regions: the boot path has no heap.
#[derive(Clone, Copy)]
pub struct Regions {
    list: [Region; MAX_REGIONS],
    len: usize,
}

impl Regions {
    pub(crate) const fn new() -> Self {
        Self {
            list: [Region { start: 0, end: 0 }; MAX_REGIONS],
            len: 0,
        }
    }

    /// The regions, in the order they were added.
    pub fn as_slice(&self) -> &[Region] {
        &self.list[..self.len]
    }

    /// Adds `start..end`, shrunk to whole pages. Ranges past the table size
    /// are dropped: losing memory is better than failing to boot.
    pub(crate) fn add(&mut self, start: u64, end: u64) {
        let start = align_up(start as usize, PAGE_SIZE) as u64;
        let end = align_down(end as usize, PAGE_SIZE) as u64;
        if start < end && self.len < MAX_REGIONS {
            self.list[self.len] = Region { start, end };
            self.len += 1;
        }
    }

    /// Removes `start..end` (grown to whole pages) from every region.
    pub(crate) fn remove(&mut self, start: u64, end: u64) {
        let start = align_down(start as usize, PAGE_SIZE) as u64;
        let end = align_up(end as usize, PAGE_SIZE) as u64;
        let mut i = 0;
        while i < self.len {
            let r = self.list[i];
            if end <= r.start || start >= r.end {
                i += 1;
                continue;
            }
            // Keep what is left below and above the hole.
            self.list[i] = Region {
                start: r.start,
                end: start.max(r.start),
            };
            let above = Region {
                start: end.min(r.end),
                end: r.end,
            };
            if !above.is_empty() {
                if self.list[i].is_empty() {
                    self.list[i] = above;
                } else if self.len < MAX_REGIONS {
                    self.list[self.len] = above;
                    self.len += 1;
                }
            }
            if self.list[i].is_empty() {
                self.len -= 1;
                self.list[i] = self.list[self.len];
            } else {
                i += 1;
            }
        }
    }

    /// Takes `pages` frames from the start of the first region that has them.
    pub(crate) fn take(&mut self, pages: usize) -> Option<u64> {
        let bytes = (pages * PAGE_SIZE) as u64;
        let r = self.list[..self.len]
            .iter_mut()
            .find(|r| r.len() >= bytes)?;
        let at = r.start;
        r.start += bytes;
        Some(at)
    }
}

/// The machine as found at boot.
pub struct BootInfo {
    /// All RAM, before anything was taken from it.
    pub ram: Regions,
    /// The kernel command line.
    pub cmdline: &'static str,
    /// A boot payload (`-initrd` on QEMU): where it is and how long.
    pub payload: Option<(PhysAddr, usize)>,
    /// CPUs the machine has, the boot CPU included.
    pub cpus: usize,
    /// Random bytes the VMM generated for this boot (`/chosen/rng-seed`),
    /// empty where the machine has no way to pass them.
    pub seed: Seed,
    /// The wall-clock time read from the machine's clock at boot, in
    /// seconds since the Unix epoch, where the machine has one.
    pub wall_clock: Option<u64>,
    /// The PCI bus, where the devices are.
    pub pci: Option<PciHost>,
}

/// The PCI host bridge as the machine describes it.
#[derive(Debug, Clone, Copy)]
pub struct PciHost {
    /// The configuration space of bus 0 (ECAM): 4 KiB per function.
    pub ecam: PhysAddr,
    /// Buses the configuration space covers.
    pub buses: u32,
    /// The window device registers are placed in: start and length.
    pub mmio: (u64, u64),
    /// Where the VMM may have placed 64-bit registers itself (start and
    /// length; empty for nowhere): kept there, but the kernel places
    /// nothing there. Firecracker puts every register block above 4 GiB.
    pub high: (u64, u64),
}

/// Whether any of the physical range `start..end` is RAM.
pub fn is_ram(start: u64, end: u64) -> bool {
    crate::arch::is_ram(start, end)
}

/// Most seed bytes kept from the VMM.
pub const MAX_SEED: usize = 64;

/// Entropy handed over at boot.
#[derive(Clone, Copy)]
pub struct Seed {
    bytes: [u8; MAX_SEED],
    len: usize,
}

impl Seed {
    /// No seed.
    pub const fn empty() -> Self {
        Self {
            bytes: [0; MAX_SEED],
            len: 0,
        }
    }

    /// The first `MAX_SEED` bytes of `data`.
    pub(crate) fn from_bytes(data: &[u8]) -> Self {
        let mut seed = Self::empty();
        seed.len = data.len().min(MAX_SEED);
        seed.bytes[..seed.len].copy_from_slice(&data[..seed.len]);
        seed
    }

    /// The bytes.
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// A payload named on the command line as `payload=ADDRESS,LENGTH` (both
/// hexadecimal with `0x`, or decimal): how a loader that has no notion of a
/// boot module (QEMU's generic loader) says where it put the program. The
/// range is accepted only if it lies inside `ram`.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn payload_from_cmdline(cmdline: &str, ram: &Regions) -> Option<(PhysAddr, usize)> {
    let number = |s: &str| match s.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
    };
    let spec = cmdline
        .split_ascii_whitespace()
        .take_while(|w| *w != "--")
        .find_map(|w| w.strip_prefix("payload="))?;
    let (addr, len) = spec.split_once(',')?;
    let (addr, len) = (number(addr)?, number(len)?);
    let end = addr.checked_add(len)?;
    (len > 0
        && ram
            .as_slice()
            .iter()
            .any(|r| r.start <= addr && end <= r.end))
    .then_some((PhysAddr(addr), len as usize))
}

/// RAM nobody owns yet. The hardware layer takes its page tables from here
/// while it boots; the kernel takes the rest for its frame allocator.
struct BootMem {
    free: UnsafeCell<Regions>,
    taken: AtomicBool,
}

// SAFETY: only the boot CPU touches `free`, before any other CPU runs, and
// only until `taken` is set.
unsafe impl Sync for BootMem {}

static BOOT_MEM: BootMem = BootMem {
    free: UnsafeCell::new(Regions::new()),
    taken: AtomicBool::new(false),
};

/// Sets the free memory. Called once by the architecture's boot code.
pub(crate) fn set_free(regions: Regions) {
    // SAFETY: single CPU, before the kernel runs; see `BootMem`.
    unsafe { *BOOT_MEM.free.get() = regions };
}

/// Allocates zeroed frames during boot.
pub(crate) fn early_alloc(pages: usize) -> Option<PhysAddr> {
    if BOOT_MEM.taken.load(Ordering::Relaxed) {
        return None;
    }
    // SAFETY: single CPU, before `take_free_memory`; see `BootMem`.
    let at = unsafe { (*BOOT_MEM.free.get()).take(pages)? };
    let pa = PhysAddr(at);
    // SAFETY: the frames were free RAM, are in the direct map, and are now ours.
    unsafe { core::ptr::write_bytes(pa.as_ptr::<u8>(), 0, pages * PAGE_SIZE) };
    Some(pa)
}

/// Whether the kernel has taken the free memory, and with it the job of
/// allocating frames.
pub(crate) fn kernel_owns_memory() -> bool {
    BOOT_MEM.taken.load(Ordering::Relaxed)
}

/// Hands the kernel the RAM that is still free. From this call on, every
/// frame the hardware layer needs comes from the kernel's allocator. Returns
/// `None` after the first call.
pub fn take_free_memory() -> Option<Regions> {
    if BOOT_MEM.taken.swap(true, Ordering::AcqRel) {
        return None;
    }
    // SAFETY: `taken` is set, so nothing else reads `free` again.
    Some(unsafe { *BOOT_MEM.free.get() })
}

/// Allocates a slice that lives forever, during boot, with each element
/// built by `init`. This is how the kernel gets its per-frame tables, which
/// are too large for the heap and needed before it works.
pub fn early_slice<T>(len: usize, mut init: impl FnMut(usize) -> T) -> Option<&'static mut [T]> {
    assert!(core::mem::align_of::<T>() <= PAGE_SIZE);
    let bytes = len.checked_mul(core::mem::size_of::<T>())?;
    let pa = early_alloc(align_up(bytes.max(1), PAGE_SIZE) / PAGE_SIZE)?;
    let ptr = pa.as_ptr::<T>();
    for i in 0..len {
        // SAFETY: `ptr` points to `len` elements of freshly allocated memory
        // nobody else references; each is written before the slice is formed.
        unsafe { ptr.add(i).write(init(i)) };
    }
    // SAFETY: all `len` elements are initialised and the memory is never freed.
    Some(unsafe { core::slice::from_raw_parts_mut(ptr, len) })
}
