//! The PCI bus: finding devices and giving their registers an address.
//!
//! The machine has one bus without bridges. A VMM may hand the registers
//! over already placed (the Jerboa VMM does) or leave it to the guest (QEMU
//! without firmware does); either way they end inside the window the
//! machine describes, or the device is not used.

use alloc::vec::Vec;

use jk_core::pci::{
    BARS, Bar, COMMAND_INTX_OFF, COMMAND_MASTER, COMMAND_MEMORY, CONFIG_SIZE, Config, OFFSET_BAR0,
    OFFSET_COMMAND,
};
use jk_hal::addr::PhysAddr;
use jk_hal::boot::PciHost;
use jk_hal::paging::Mmio;

use crate::klog;

/// Devices on the bus.
const SLOTS: u8 = 32;
/// The largest register block worth mapping: virtio needs kilobytes.
const BAR_MAX: u64 = 16 << 20;

pub struct Bus {
    /// Configuration space of bus 0: 4 KiB per function, eight functions
    /// per device.
    ecam: Mmio,
    window: (u64, u64),
    /// Where ranges the VMM placed above 4 GiB are kept.
    high: (u64, u64),
}

/// A device found on the bus.
pub struct Function {
    pub slot: u8,
    /// Its configuration space, read after its registers were placed.
    pub config: Config,
    /// Address and size of each memory range it has.
    pub bars: [Option<(u64, u64)>; BARS],
}

impl Bus {
    pub fn new(host: PciHost) -> Bus {
        Bus {
            ecam: Mmio::map(host.ecam, 1 << 20),
            window: (host.mmio.0, host.mmio.0.saturating_add(host.mmio.1)),
            high: (host.high.0, host.high.0.saturating_add(host.high.1)),
        }
    }

    fn at(slot: u8, off: usize) -> usize {
        assert!(slot < SLOTS && off < 4096);
        (slot as usize) << 15 | off
    }

    pub fn read16(&self, slot: u8, off: usize) -> u16 {
        self.ecam.read(Self::at(slot, off))
    }

    pub fn read32(&self, slot: u8, off: usize) -> u32 {
        self.ecam.read(Self::at(slot, off))
    }

    pub fn write16(&self, slot: u8, off: usize, value: u16) {
        self.ecam.write(Self::at(slot, off), value);
    }

    pub fn write32(&self, slot: u8, off: usize, value: u32) {
        self.ecam.write(Self::at(slot, off), value);
    }

    fn config(&self, slot: u8) -> Config {
        let mut config = Config([0xff; CONFIG_SIZE]);
        // Without a device the vendor reads as all ones: skip the rest.
        if self.read16(slot, 0) != 0xffff {
            for off in (0..CONFIG_SIZE).step_by(4) {
                let word = if config.is_window(off) {
                    0
                } else {
                    self.read32(slot, off)
                };
                config.0[off..off + 4].copy_from_slice(&word.to_le_bytes());
            }
        }
        config
    }

    /// Lets the device answer at its registers, read and write guest
    /// memory, and nothing else.
    pub fn enable(&self, slot: u8) {
        let command = self.read16(slot, OFFSET_COMMAND);
        self.write16(
            slot,
            OFFSET_COMMAND,
            command | COMMAND_MEMORY | COMMAND_MASTER | COMMAND_INTX_OFF,
        );
    }

    /// Lets the device pull its interrupt wire: for a machine that cannot
    /// take its interrupts as messages.
    pub fn wire(&self, slot: u8) {
        let command = self.read16(slot, OFFSET_COMMAND);
        self.write16(slot, OFFSET_COMMAND, command & !COMMAND_INTX_OFF);
    }

    /// How big the memory range of register `index` is: the device says
    /// which address bits it decodes when all of them are written.
    fn bar_size(&self, slot: u8, index: usize, wide: bool) -> u64 {
        let off = OFFSET_BAR0 + index * 4;
        let old = (
            self.read32(slot, off),
            if wide { self.read32(slot, off + 4) } else { 0 },
        );
        self.write32(slot, off, !0);
        let mut mask = u64::from(self.read32(slot, off) & !0xf);
        self.write32(slot, off, old.0);
        if wide {
            self.write32(slot, off + 4, !0);
            mask |= u64::from(self.read32(slot, off + 4)) << 32;
            self.write32(slot, off + 4, old.1);
        }
        if mask == 0 {
            0
        } else {
            1 << mask.trailing_zeros()
        }
    }

    /// Finds the devices and makes sure each memory range has an address
    /// in the window.
    pub fn scan(&self) -> Vec<Function> {
        struct Range {
            slot: u8,
            index: usize,
            wide: bool,
            addr: u64,
            size: u64,
            placed: bool,
        }
        let mut slots = Vec::new();
        let mut ranges: Vec<Range> = Vec::new();
        for slot in 0..SLOTS {
            let config = self.config(slot);
            if !config.present() || !config.is_endpoint() {
                continue;
            }
            slots.push(slot);
            // Sizing a range moves it for an instant: the device must not
            // answer memory accesses meanwhile.
            let command = config.command();
            self.write16(slot, OFFSET_COMMAND, command & !COMMAND_MEMORY);
            for index in 0..BARS {
                let Bar::Memory { addr, wide } = config.bar(index) else {
                    continue;
                };
                let size = self.bar_size(slot, index, wide);
                if size == 0 || size > BAR_MAX {
                    continue;
                }
                ranges.push(Range {
                    slot,
                    index,
                    wide,
                    addr,
                    size,
                    placed: false,
                });
            }
            self.write16(slot, OFFSET_COMMAND, command);
        }

        // Keep what the VMM placed well: inside the window, or a wide
        // range in the high window and clear of RAM; aligned; and clear of
        // the ranges kept before it.
        let (start, end) = self.window;
        let inside = |addr: u64, size: u64, (start, end): (u64, u64)| {
            addr >= start && addr.checked_add(size).is_some_and(|e| e <= end)
        };
        for i in 0..ranges.len() {
            let r = &ranges[i];
            let high = r.wide
                && inside(r.addr, r.size, self.high)
                && !jk_hal::boot::is_ram(r.addr, r.addr + r.size);
            let fits =
                (inside(r.addr, r.size, self.window) || high) && r.addr.is_multiple_of(r.size);
            let clear = ranges[..i]
                .iter()
                .all(|o| !o.placed || o.addr + o.size <= r.addr || r.addr + r.size <= o.addr);
            ranges[i].placed = fits && clear;
        }
        // Place the rest above them, in the window.
        let mut next = ranges
            .iter()
            .filter(|r| r.placed && r.addr < end)
            .map(|r| r.addr + r.size)
            .max()
            .unwrap_or(start);
        for r in ranges.iter_mut().filter(|r| !r.placed) {
            let addr = next.next_multiple_of(r.size);
            if addr.checked_add(r.size).is_none_or(|e| e > end) {
                klog!(
                    "pci: no room for a range of {} KiB of slot {}",
                    r.size >> 10,
                    r.slot
                );
                continue;
            }
            next = addr + r.size;
            let command = self.read16(r.slot, OFFSET_COMMAND);
            self.write16(r.slot, OFFSET_COMMAND, command & !COMMAND_MEMORY);
            let off = OFFSET_BAR0 + r.index * 4;
            self.write32(r.slot, off, addr as u32);
            if r.wide {
                self.write32(r.slot, off + 4, (addr >> 32) as u32);
            }
            self.write16(r.slot, OFFSET_COMMAND, command);
            r.addr = addr;
            r.placed = true;
        }

        slots
            .into_iter()
            .map(|slot| {
                let mut bars = [None; BARS];
                for r in ranges.iter().filter(|r| r.slot == slot && r.placed) {
                    bars[r.index] = Some((r.addr, r.size));
                }
                Function {
                    slot,
                    config: self.config(slot),
                    bars,
                }
            })
            .collect()
    }
}

/// Registers of a device: part of one of its memory ranges.
pub struct Registers {
    map: Mmio,
    len: usize,
}

impl Registers {
    /// Maps `len` bytes at `offset` of the range `bar` of `function`, if
    /// the range has them.
    pub fn map(function: &Function, bar: u8, offset: u32, len: u32) -> Option<Registers> {
        let (addr, size) = (*function.bars.get(bar as usize)?)?;
        let end = u64::from(offset).checked_add(u64::from(len))?;
        (len > 0 && end <= size).then(|| Registers {
            map: Mmio::map(PhysAddr(addr + u64::from(offset)), len as usize),
            len: len as usize,
        })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether a register of `size` bytes at `off` exists.
    pub fn has(&self, off: usize, size: usize) -> bool {
        off.is_multiple_of(size) && off.checked_add(size).is_some_and(|end| end <= self.len)
    }

    pub fn read8(&self, off: usize) -> u8 {
        self.map.read(off)
    }

    pub fn read16(&self, off: usize) -> u16 {
        self.map.read(off)
    }

    pub fn read32(&self, off: usize) -> u32 {
        self.map.read(off)
    }

    pub fn write8(&self, off: usize, value: u8) {
        self.map.write(off, value);
    }

    pub fn write16(&self, off: usize, value: u16) {
        self.map.write(off, value);
    }

    pub fn write32(&self, off: usize, value: u32) {
        self.map.write(off, value);
    }
}
