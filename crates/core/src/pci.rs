//! Reading what a PCI device says about itself.
//!
//! A device's configuration space is written by the VMM: every offset and
//! length in it is checked here before the kernel uses it to find
//! registers. The kernel copies the first 256 bytes and this module reads
//! the copy.
//!
//! Sources: PCI Local Bus 3.0, section 6 (header, capabilities, MSI-X);
//! VIRTIO 1.2, section 4.1.4 (virtio structures in PCI capabilities).

/// Bytes of configuration space this module reads.
pub const CONFIG_SIZE: usize = 256;

pub const VENDOR_VIRTIO: u16 = 0x1af4;
/// Device IDs of modern virtio devices start here: this plus the virtio
/// device type.
pub const DEVICE_VIRTIO_BASE: u16 = 0x1040;

/// Command register (offset 4): the device answers memory accesses.
pub const COMMAND_MEMORY: u16 = 1 << 1;
/// The device may read and write guest memory.
pub const COMMAND_MASTER: u16 = 1 << 2;
/// The device does not raise its legacy interrupt line.
pub const COMMAND_INTX_OFF: u16 = 1 << 10;

pub const OFFSET_COMMAND: usize = 0x04;
pub const OFFSET_BAR0: usize = 0x10;
/// Which of the slot's four wires the device pulls: 1 to 4, 0 for none.
pub const OFFSET_INTERRUPT_PIN: usize = 0x3d;
/// Base address registers of a device (not a bridge).
pub const BARS: usize = 6;

const CAP_VENDOR: u8 = 0x09;
const CAP_MSIX: u8 = 0x11;
/// More capabilities than fit in 256 bytes means the list loops.
const CAPS_MAX: usize = 48;

/// A copy of a function's configuration space.
#[derive(Clone)]
pub struct Config(pub [u8; CONFIG_SIZE]);

/// What a base address register holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bar {
    /// Unused, an I/O port range, or the high half of the one before.
    None,
    /// A memory range at `addr`; `wide` when the address has 64 bits and
    /// takes the next register too.
    Memory { addr: u64, wide: bool },
}

impl Config {
    fn u8(&self, off: usize) -> u8 {
        self.0[off]
    }

    fn u16(&self, off: usize) -> u16 {
        u16::from_le_bytes([self.0[off], self.0[off + 1]])
    }

    fn u32(&self, off: usize) -> u32 {
        u32::from_le_bytes([
            self.0[off],
            self.0[off + 1],
            self.0[off + 2],
            self.0[off + 3],
        ])
    }

    /// Whether a device answers at this address at all.
    pub fn present(&self) -> bool {
        self.vendor() != 0xffff
    }

    pub fn vendor(&self) -> u16 {
        self.u16(0)
    }

    /// Which of its slot's four wires the device pulls: 1 to 4, or 0.
    pub fn interrupt_pin(&self) -> u8 {
        self.u8(OFFSET_INTERRUPT_PIN)
    }

    pub fn device(&self) -> u16 {
        self.u16(2)
    }

    pub fn command(&self) -> u16 {
        self.u16(OFFSET_COMMAND)
    }

    /// Whether the header is the one of a device, with six base address
    /// registers, and not of a bridge.
    pub fn is_endpoint(&self) -> bool {
        self.u8(0x0e) & 0x7f == 0
    }

    /// The virtio device type, if this is a modern virtio device.
    pub fn virtio_type(&self) -> Option<u16> {
        (self.vendor() == VENDOR_VIRTIO && self.is_endpoint())
            .then(|| self.device().checked_sub(DEVICE_VIRTIO_BASE))
            .flatten()
            .filter(|kind| (1..0x40).contains(kind))
    }

    /// Base address register `index`.
    pub fn bar(&self, index: usize) -> Bar {
        if index >= BARS || (index > 0 && self.is_wide(index - 1)) {
            return Bar::None;
        }
        let low = self.u32(OFFSET_BAR0 + index * 4);
        if low & 1 != 0 {
            return Bar::None;
        }
        let wide = self.is_wide(index);
        if wide && index + 1 >= BARS {
            return Bar::None;
        }
        let high = if wide {
            self.u32(OFFSET_BAR0 + index * 4 + 4)
        } else {
            0
        };
        Bar::Memory {
            addr: u64::from(high) << 32 | u64::from(low & !0xf),
            wide,
        }
    }

    fn is_wide(&self, index: usize) -> bool {
        // The low half of a 64-bit register is never itself a high half:
        // look back as far as needed.
        let mut wide = false;
        let mut at = 0;
        while at <= index {
            let low = self.u32(OFFSET_BAR0 + at * 4);
            wide = low & 1 == 0 && low >> 1 & 3 == 2;
            if at == index {
                break;
            }
            at += if wide { 2 } else { 1 };
            if at > index {
                return false;
            }
        }
        wide
    }

    /// Whether the 32 bits at `off` are the data window of a virtio
    /// `VIRTIO_PCI_CAP_PCI_CFG` capability among those already read: an
    /// access there reaches the device's registers, so a copy of the
    /// configuration space leaves it alone. Firecracker answers a read of
    /// that window it was not set up for with a warning on its console.
    pub fn is_window(&self, off: usize) -> bool {
        self.capabilities().any(|(kind, at)| {
            kind == CAP_VENDOR && at + 20 <= CONFIG_SIZE && self.u8(at + 3) == 5 && at + 16 == off
        })
    }

    /// The capabilities: each one's kind and where it starts.
    pub fn capabilities(&self) -> impl Iterator<Item = (u8, usize)> + '_ {
        // Bit 4 of the status register says there is a list.
        let mut at = if self.u16(0x06) & 1 << 4 != 0 {
            self.u8(0x34) as usize & !3
        } else {
            0
        };
        let mut left = CAPS_MAX;
        core::iter::from_fn(move || {
            // A capability lies after the header and has at least a kind
            // and a link.
            if at < 0x40 || at + 2 > CONFIG_SIZE || left == 0 {
                return None;
            }
            left -= 1;
            let found = (self.u8(at), at);
            at = self.u8(at + 1) as usize & !3;
            Some(found)
        })
    }
}

/// Registers inside one of the device's memory ranges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub bar: u8,
    pub offset: u32,
    pub len: u32,
}

/// Where a virtio device keeps what a driver needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioLayout {
    /// Features, status and the queues' set-up.
    pub common: Region,
    /// Where the driver writes to say a queue has new requests.
    pub notify: Region,
    /// The address for queue `q` is its `queue_notify_off` times this.
    pub notify_multiplier: u32,
    /// The configuration of this kind of device, if it has any.
    pub device: Option<Region>,
    /// The byte that says why a wired interrupt was raised, and lowers
    /// the wire when read. Only a machine without messages needs it.
    pub isr: Option<Region>,
    /// The MSI-X capability: its offset in configuration space.
    pub msix: usize,
    /// The MSI-X table: 16 bytes per entry.
    pub msix_table: Region,
    pub msix_entries: u16,
}

/// Why a device cannot be driven.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    /// No common configuration: a legacy device, or not virtio at all.
    NoCommon,
    NoNotify,
    /// The machine contract makes MSI-X mandatory.
    NoMsix,
    /// A structure that is too small, misaligned or in no memory range.
    Malformed,
}

/// The registers every driver touches before it knows anything else.
pub const COMMON_LEN: u32 = 56;

/// Finds the virtio structures and the MSI-X table of a device.
pub fn virtio_layout(config: &Config) -> Result<VirtioLayout, LayoutError> {
    let mut common = None;
    let mut notify = None;
    let mut device = None;
    let mut isr = None;
    let mut msix = None;
    for (kind, at) in config.capabilities() {
        match kind {
            CAP_MSIX if at + 12 <= CONFIG_SIZE && msix.is_none() => {
                let table = config.u32(at + 4);
                let entries = (config.u16(at + 2) & 0x7ff) + 1;
                let region = Region {
                    bar: (table & 7) as u8,
                    offset: table & !7,
                    len: u32::from(entries) * 16,
                };
                msix = Some((at, region, entries));
            }
            // cap_len at +2, cfg_type at +3, bar at +4, offset at +8,
            // length at +12.
            CAP_VENDOR if at + 16 <= CONFIG_SIZE => {
                let region = Region {
                    bar: config.u8(at + 4),
                    offset: config.u32(at + 8),
                    len: config.u32(at + 12),
                };
                // The first structure of each kind is the one to use.
                match config.u8(at + 3) {
                    1 if common.is_none() => common = Some(region),
                    2 if notify.is_none() && at + 20 <= CONFIG_SIZE => {
                        notify = Some((region, config.u32(at + 16)));
                    }
                    3 if isr.is_none() => isr = Some(region),
                    4 if device.is_none() => device = Some(region),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    let common = common.ok_or(LayoutError::NoCommon)?;
    let (notify, notify_multiplier) = notify.ok_or(LayoutError::NoNotify)?;
    let (msix, msix_table, msix_entries) = msix.ok_or(LayoutError::NoMsix)?;
    let sound = |r: &Region, min: u32| {
        matches!(config.bar(r.bar as usize), Bar::Memory { .. })
            && r.offset.is_multiple_of(4)
            && r.len >= min
            && r.offset.checked_add(r.len).is_some()
    };
    if !sound(&common, COMMON_LEN)
        || !sound(&notify, 2)
        || !sound(&msix_table, 16)
        || device.as_ref().is_some_and(|d| !sound(d, 1))
        || isr.as_ref().is_some_and(|i| !sound(i, 1))
        || notify_multiplier > 4096
    {
        return Err(LayoutError::Malformed);
    }
    Ok(VirtioLayout {
        common,
        notify,
        notify_multiplier,
        device,
        isr,
        msix,
        msix_table,
        msix_entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put16(c: &mut Config, off: usize, v: u16) {
        c.0[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }

    fn put32(c: &mut Config, off: usize, v: u32) {
        c.0[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn vendor_cap(c: &mut Config, at: usize, next: u8, kind: u8, bar: u8, offset: u32, len: u32) {
        c.0[at] = CAP_VENDOR;
        c.0[at + 1] = next;
        c.0[at + 2] = 16;
        c.0[at + 3] = kind;
        c.0[at + 4] = bar;
        put32(c, at + 8, offset);
        put32(c, at + 12, len);
    }

    /// The block device of the machine contract: registers in BAR0, the
    /// MSI-X table in BAR1.
    fn contract_device() -> Config {
        let mut c = Config([0; CONFIG_SIZE]);
        put16(&mut c, 0, VENDOR_VIRTIO);
        put16(&mut c, 2, DEVICE_VIRTIO_BASE + 2);
        put16(&mut c, 6, 1 << 4);
        put32(&mut c, 0x10, 0x1000_0000);
        put32(&mut c, 0x14, 0x1000_4000);
        c.0[0x34] = 0x40;
        vendor_cap(&mut c, 0x40, 0x50, 1, 0, 0, 56);
        vendor_cap(&mut c, 0x50, 0x64, 2, 0, 0x3000, 0x1000);
        put32(&mut c, 0x60, 4);
        vendor_cap(&mut c, 0x64, 0x74, 3, 0, 0x1000, 4);
        vendor_cap(&mut c, 0x74, 0x84, 4, 0, 0x2000, 0x1000);
        c.0[0x84] = CAP_MSIX;
        c.0[0x85] = 0;
        put16(&mut c, 0x86, 1);
        put32(&mut c, 0x88, 1);
        c
    }

    #[test]
    fn the_contract_device_is_understood() {
        let c = contract_device();
        assert_eq!(c.virtio_type(), Some(2));
        assert_eq!(
            c.bar(0),
            Bar::Memory {
                addr: 0x1000_0000,
                wide: false
            }
        );
        assert_eq!(
            c.bar(1),
            Bar::Memory {
                addr: 0x1000_4000,
                wide: false
            }
        );
        assert_eq!(
            virtio_layout(&c),
            Ok(VirtioLayout {
                common: Region {
                    bar: 0,
                    offset: 0,
                    len: 56
                },
                notify: Region {
                    bar: 0,
                    offset: 0x3000,
                    len: 0x1000
                },
                notify_multiplier: 4,
                device: Some(Region {
                    bar: 0,
                    offset: 0x2000,
                    len: 0x1000
                }),
                isr: Some(Region {
                    bar: 0,
                    offset: 0x1000,
                    len: 4
                }),
                msix: 0x84,
                msix_table: Region {
                    bar: 1,
                    offset: 0,
                    len: 32
                },
                msix_entries: 2,
            })
        );
    }

    // Read in order, one dword at a time, as the kernel copies it: the
    // window is known before it is reached, and nothing else is skipped.
    #[test]
    fn the_pci_cfg_window_is_not_read() {
        let mut full = contract_device();
        full.0[0x85] = 0x90;
        vendor_cap(&mut full, 0x90, 0, 5, 0, 0, 0);
        full.0[0x92] = 20;
        let mut copy = Config([0xff; CONFIG_SIZE]);
        let mut skipped = alloc::vec::Vec::new();
        for off in (0..CONFIG_SIZE).step_by(4) {
            if copy.is_window(off) {
                skipped.push(off);
                copy.0[off..off + 4].fill(0);
            } else {
                copy.0[off..off + 4].copy_from_slice(&full.0[off..off + 4]);
            }
        }
        assert_eq!(skipped, [0xa0]);
        assert_eq!(virtio_layout(&copy), virtio_layout(&full));
        assert!(!contract_device().is_window(0x50 + 16));
    }

    #[test]
    fn wide_registers_take_two_slots() {
        let mut c = Config([0; CONFIG_SIZE]);
        put32(&mut c, 0x10, 0xc000_0004);
        put32(&mut c, 0x14, 0x0000_0001);
        put32(&mut c, 0x18, 0xd000_0000);
        put32(&mut c, 0x1c, 0x0000_e001);
        // The last register cannot be the low half of anything.
        put32(&mut c, 0x24, 0x0000_0004);
        assert_eq!(
            c.bar(0),
            Bar::Memory {
                addr: 0x1_c000_0000,
                wide: true
            }
        );
        assert_eq!(c.bar(1), Bar::None, "the high half is not a register");
        assert_eq!(
            c.bar(2),
            Bar::Memory {
                addr: 0xd000_0000,
                wide: false
            }
        );
        assert_eq!(c.bar(3), Bar::None, "an I/O range");
        assert_eq!(c.bar(5), Bar::None);
        assert_eq!(c.bar(6), Bar::None);
    }

    #[test]
    fn what_is_missing_is_named() {
        let mut c = contract_device();
        c.0[0x43] = 9;
        assert_eq!(virtio_layout(&c), Err(LayoutError::NoCommon));
        let mut c = contract_device();
        c.0[0x53] = 9;
        assert_eq!(virtio_layout(&c), Err(LayoutError::NoNotify));
        let mut c = contract_device();
        c.0[0x75] = 0;
        assert_eq!(virtio_layout(&c), Err(LayoutError::NoMsix));
        let mut c = contract_device();
        put16(&mut c, 6, 0);
        assert_eq!(
            virtio_layout(&c),
            Err(LayoutError::NoCommon),
            "no capability list"
        );
        let mut c = contract_device();
        put16(&mut c, 2, 0x1001);
        assert_eq!(c.virtio_type(), None, "a transitional device");
    }

    #[test]
    fn malformed_structures_are_refused() {
        let broken: [fn(&mut Config); 7] = [
            |c| put32(c, 0x4c, 55), // common configuration too short
            |c| {
                // In a range of I/O ports. (An unused register reads as
                // memory at address zero: the kernel finds it has no size.)
                put32(c, 0x18, 1);
                c.0[0x44] = 2;
            },
            |c| c.0[0x44] = 7,               // in a range that does not exist
            |c| put32(c, 0x58, 0x3002),      // misaligned
            |c| put32(c, 0x58, 0xffff_fffc), // offset plus length overflows
            |c| put32(c, 0x60, 1 << 20),     // absurd multiplier
            |c| put32(c, 0x88, 7),           // MSI-X table in no range
        ];
        for (i, f) in broken.iter().enumerate() {
            let mut c = contract_device();
            f(&mut c);
            assert_eq!(virtio_layout(&c), Err(LayoutError::Malformed), "case {i}");
        }
    }

    #[test]
    fn a_capability_list_that_loops_ends() {
        let mut c = contract_device();
        c.0[0x85] = 0x40;
        assert_eq!(c.capabilities().count(), CAPS_MAX);
        assert!(virtio_layout(&c).is_ok());
        // Links into the header or past the end stop the walk.
        let mut c = contract_device();
        c.0[0x41] = 0x10;
        assert_eq!(c.capabilities().count(), 1);
        let mut c = contract_device();
        c.0[0x41] = 0xff;
        assert_eq!(c.capabilities().count(), 2);
    }

    #[test]
    #[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
    fn no_bytes_make_it_panic() {
        // Every byte pattern is a possible device: sweep cheap ones.
        let mut state = 0x2545_f491u32;
        for _ in 0..20_000 {
            let mut c = contract_device();
            for _ in 0..8 {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                c.0[state as usize % CONFIG_SIZE] = (state >> 8) as u8;
            }
            let _ = virtio_layout(&c);
            for i in 0..8 {
                let _ = c.bar(i);
            }
            let _ = c.virtio_type();
        }
    }
}
