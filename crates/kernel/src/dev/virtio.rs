//! The virtio transport over PCI: negotiating with a device and setting up
//! its queues.
//!
//! VIRTIO 1.2, sections 3.1 (initialization) and 4.1 (PCI). Only modern
//! devices with MSI-X, as the machine contract fixes.

use alloc::sync::Arc;

use jk_core::pci::{self, COMMON_LEN, VirtioLayout};
use jk_core::virtq::{self, Layout, MAX_SIZE, Queue};
use jk_hal::addr::PAGE_SIZE;
use jk_hal::dma::Dma;
use jk_hal::irq;

use super::pci::{Bus, Function, Registers};

pub const TYPE_NET: u16 = 1;
pub const TYPE_BLOCK: u16 = 2;
pub const TYPE_CONSOLE: u16 = 3;
pub const TYPE_ENTROPY: u16 = 4;
pub const TYPE_BALLOON: u16 = 5;
pub const TYPE_9P: u16 = 9;
pub const TYPE_VSOCK: u16 = 19;

/// Buffers may be described in a table of their own.
pub const F_INDIRECT_DESC: u64 = 1 << 28;
/// Each side says at which index it wants to be told.
pub const F_EVENT_IDX: u64 = 1 << 29;
/// The device follows the standard, not the legacy drafts.
pub const F_VERSION_1: u64 = 1 << 32;

const STATUS_ACKNOWLEDGE: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;
const STATUS_FAILED: u8 = 128;

// The common configuration.
const DEVICE_FEATURE_SELECT: usize = 0;
const DEVICE_FEATURE: usize = 4;
const DRIVER_FEATURE_SELECT: usize = 8;
const DRIVER_FEATURE: usize = 12;
const CONFIG_VECTOR: usize = 16;
const NUM_QUEUES: usize = 18;
const DEVICE_STATUS: usize = 20;
const QUEUE_SELECT: usize = 22;
const QUEUE_SIZE: usize = 24;
const QUEUE_VECTOR: usize = 26;
const QUEUE_ENABLE: usize = 28;
const QUEUE_NOTIFY_OFF: usize = 30;
const QUEUE_DESC: usize = 32;
const QUEUE_DRIVER: usize = 40;
const QUEUE_DEVICE: usize = 48;

const NO_VECTOR: u16 = 0xffff;
/// MSI-X message control: the capability is in use.
const MSIX_ENABLE: u16 = 1 << 15;
/// How many times the status is read while a device resets.
const RESET_POLLS: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The device does not describe itself as the contract says.
    Layout(pci::LayoutError),
    /// Registers outside the device's memory ranges.
    Registers,
    /// The device never finished resetting.
    Reset,
    /// The device did not take a step of its initialization.
    Status,
    /// The device lacks a feature the driver cannot work without, or
    /// refused the set the driver chose.
    Features,
    /// No such queue, or the device did not accept its set-up.
    Queue,
    /// No interrupt left for the queue.
    Interrupt,
    NoMemory,
    /// The device's own configuration makes no sense.
    Config,
}

/// A virtio device being driven.
pub struct Device {
    slot: u8,
    layout: VirtioLayout,
    common: Registers,
    notify: Arc<Registers>,
    config: Option<Registers>,
    msix: Registers,
    /// The interrupt of the device's wire and the register that says
    /// whether it pulled it, on a machine without messages.
    wired: Option<(u32, Arc<Registers>)>,
    features: u64,
}

impl Device {
    /// Takes the device of `function`: maps its registers, resets it and
    /// tells it a driver is here.
    pub fn open(bus: &'static Bus, function: &Function) -> Result<Device, Error> {
        let layout = pci::virtio_layout(&function.config).map_err(Error::Layout)?;
        let map = |r: pci::Region, len: u32| {
            Registers::map(function, r.bar, r.offset, len).ok_or(Error::Registers)
        };
        // The contract's machine signals by message. One that cannot
        // (QEMU's ARM64 machine without an interrupt translation service)
        // has a wire per device, and the device says in a register of
        // its own whether it was the one that pulled it.
        let wired = if irq::msi_supported() {
            None
        } else {
            let pin = function.config.interrupt_pin();
            let line = irq::wired(function.slot, pin).ok_or(Error::Interrupt)?;
            let isr = layout.isr.ok_or(Error::Interrupt)?;
            Some((line, Arc::new(map(isr, 1)?)))
        };
        let device = Device {
            slot: function.slot,
            layout,
            common: map(layout.common, COMMON_LEN)?,
            notify: Arc::new(map(
                layout.notify,
                layout.notify.len.min(PAGE_SIZE as u32 * 16),
            )?),
            config: layout
                .device
                .map(|r| map(r, r.len.min(PAGE_SIZE as u32)))
                .transpose()?,
            msix: map(layout.msix_table, layout.msix_table.len)?,
            wired,
            features: 0,
        };
        bus.enable(device.slot);
        if device.wired.is_some() {
            bus.wire(device.slot);
        } else {
            // Interrupts arrive as messages, each queue with its own;
            // the table starts with every entry masked.
            bus.write16(device.slot, layout.msix + 2, MSIX_ENABLE);
        }

        device.common.write8(DEVICE_STATUS, 0);
        let mut polls = 0;
        while device.common.read8(DEVICE_STATUS) != 0 {
            polls += 1;
            if polls > RESET_POLLS {
                return Err(Error::Reset);
            }
            core::hint::spin_loop();
        }
        // One bit at a time, as the standard orders them: Firecracker
        // refuses a step that skips one and leaves the device in reset.
        device.advance(STATUS_ACKNOWLEDGE)?;
        device.advance(STATUS_ACKNOWLEDGE | STATUS_DRIVER)?;
        // Changes of the device's configuration are not listened to.
        device.common.write16(CONFIG_VECTOR, NO_VECTOR);
        Ok(device)
    }

    /// Moves the device to `status` and reads it back: a device that did
    /// not take the step is not driven further.
    fn advance(&self, status: u8) -> Result<(), Error> {
        self.common.write8(DEVICE_STATUS, status);
        if self.common.read8(DEVICE_STATUS) == status {
            Ok(())
        } else {
            Err(Error::Status)
        }
    }

    /// The features the device offers.
    pub fn offered(&self) -> u64 {
        let word = |select: u32| {
            self.common.write32(DEVICE_FEATURE_SELECT, select);
            u64::from(self.common.read32(DEVICE_FEATURE))
        };
        word(0) | word(1) << 32
    }

    /// Chooses the features to use: those of `wanted` the device offers,
    /// which must include every one of `required`. Returns the choice.
    pub fn negotiate(&mut self, wanted: u64, required: u64) -> Result<u64, Error> {
        let required = required | F_VERSION_1;
        let chosen = self.offered() & (wanted | required);
        if chosen & required != required {
            self.fail();
            return Err(Error::Features);
        }
        for (select, word) in [(0, chosen as u32), (1, (chosen >> 32) as u32)] {
            self.common.write32(DRIVER_FEATURE_SELECT, select);
            self.common.write32(DRIVER_FEATURE, word);
        }
        let status = STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK;
        if self.advance(status).is_err() {
            self.fail();
            return Err(Error::Features);
        }
        self.features = chosen;
        Ok(chosen)
    }

    /// Sets up queue `index` with up to `max` entries and an interrupt of
    /// its own (on a machine with wires, the device's one). Returns the
    /// queue and the interrupt's number: the caller installs a handler
    /// with [`Device::listen`] before [`Device::start`].
    pub fn queue(&self, index: u16, max: u16) -> Result<(Vq, u32), Error> {
        let c = &self.common;
        if index >= c.read16(NUM_QUEUES) {
            return Err(Error::Queue);
        }
        c.write16(QUEUE_SELECT, index);
        let offered = c.read16(QUEUE_SIZE);
        let limit = offered.min(max).min(MAX_SIZE);
        if limit == 0 || c.read16(QUEUE_ENABLE) != 0 {
            return Err(Error::Queue);
        }
        // The largest power of two within the limit.
        let size = 1 << limit.ilog2();
        c.write16(QUEUE_SIZE, size);

        let layout = Layout::new(size);
        let order = layout.bytes.div_ceil(PAGE_SIZE).next_power_of_two().ilog2() as usize;
        let ring = Dma::alloc(order).ok_or(Error::NoMemory)?;
        let base = ring.phys().0;
        for (register, addr) in [
            (QUEUE_DESC, base),
            (QUEUE_DRIVER, base + layout.avail as u64),
            (QUEUE_DEVICE, base + layout.used as u64),
        ] {
            c.write32(register, addr as u32);
            c.write32(register + 4, (addr >> 32) as u32);
        }

        let line = match &self.wired {
            Some((line, _)) => *line,
            None => {
                // Entry 0 of the table would be the configuration's;
                // queue `n` takes entry `n + 1`, as the contract sizes
                // the table.
                let entry = index + 1;
                let at = entry as usize * 16;
                if entry >= self.layout.msix_entries || !self.msix.has(at + 12, 4) {
                    return Err(Error::Interrupt);
                }
                let msi = irq::msi_alloc().ok_or(Error::Interrupt)?;
                self.msix.write32(at, msi.address as u32);
                self.msix.write32(at + 4, (msi.address >> 32) as u32);
                self.msix.write32(at + 8, msi.data);
                self.msix.write32(at + 12, 0);
                c.write16(QUEUE_VECTOR, entry);
                if c.read16(QUEUE_VECTOR) != entry {
                    return Err(Error::Interrupt);
                }
                msi.irq
            }
        };

        let notify_at =
            c.read16(QUEUE_NOTIFY_OFF) as usize * self.layout.notify_multiplier as usize;
        if !self.notify.has(notify_at, 2) {
            return Err(Error::Queue);
        }
        c.write16(QUEUE_ENABLE, 1);
        Ok((
            Vq {
                queue: Queue::new(Ring(ring), size, self.features & F_EVENT_IDX != 0),
                notifier: Notifier {
                    registers: self.notify.clone(),
                    at: notify_at,
                    index,
                },
            },
            line,
        ))
    }

    /// Calls `handler` when the device raises interrupt `irq`, the number
    /// [`Device::queue`] gave. On a wire that other devices share, only
    /// when this device says it raised it; asking is also what makes the
    /// device let go of the wire.
    pub fn listen(&self, irq: u32, handler: super::Handler) {
        match &self.wired {
            Some((_, isr)) => {
                let isr = isr.clone();
                super::on_interrupt(
                    irq,
                    Arc::new(move || {
                        if isr.read8(0) != 0 {
                            handler();
                        }
                    }),
                );
            }
            None => super::on_interrupt(irq, handler),
        }
    }

    /// Tells the device the driver is ready: from here it may use the
    /// queues.
    pub fn start(&self) {
        let status = STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK;
        self.common.write8(DEVICE_STATUS, status);
    }

    /// Tells the device the driver gave up on it.
    pub fn fail(&self) {
        self.common.write8(DEVICE_STATUS, STATUS_FAILED);
    }

    pub fn slot(&self) -> u8 {
        self.slot
    }

    /// Reads the device's own configuration: `None` if it has no such
    /// field.
    pub fn config8(&self, off: usize) -> Option<u8> {
        let config = self.config.as_ref()?;
        config.has(off, 1).then(|| config.read8(off))
    }

    pub fn config16(&self, off: usize) -> Option<u16> {
        let config = self.config.as_ref()?;
        config.has(off, 2).then(|| config.read16(off))
    }

    pub fn config32(&self, off: usize) -> Option<u32> {
        let config = self.config.as_ref()?;
        config.has(off, 4).then(|| config.read32(off))
    }

    /// A 64-bit field, read as two halves as the standard asks.
    pub fn config64(&self, off: usize) -> Option<u64> {
        Some(u64::from(self.config32(off)?) | u64::from(self.config32(off + 4)?) << 32)
    }
}

/// The memory of a queue, shared with the device.
pub struct Ring(Dma);

impl virtq::Mem for Ring {
    fn read_u16(&self, off: usize) -> u16 {
        self.0.read_u16(off)
    }
    fn read_u32(&self, off: usize) -> u32 {
        self.0.read_u32(off)
    }
    fn write_u16(&self, off: usize, value: u16) {
        self.0.write_u16(off, value);
    }
    fn write_u32(&self, off: usize, value: u32) {
        self.0.write_u32(off, value);
    }
    fn write_u64(&self, off: usize, value: u64) {
        self.0.write_u64(off, value);
    }
}

/// A queue of a device and the way to tell the device about it.
pub struct Vq {
    pub queue: Queue<Ring>,
    notifier: Notifier,
}

/// Tells a device that one of its queues has new requests.
#[derive(Clone)]
pub struct Notifier {
    registers: Arc<Registers>,
    at: usize,
    index: u16,
}

impl Notifier {
    /// Under a hypervisor this stops the CPU until the VMM has looked: it
    /// is the expensive step of a request, and is done without locks held.
    pub fn notify(&self) {
        self.registers.write16(self.at, self.index);
    }
}

impl Vq {
    /// The way to tell the device, for use after the queue is unlocked and
    /// [`Queue::needs_notify`] said the device wants to know.
    pub fn notifier(&self) -> Notifier {
        self.notifier.clone()
    }
}
