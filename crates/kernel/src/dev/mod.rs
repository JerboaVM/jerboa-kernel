//! Devices: the PCI bus, the virtio transport and the drivers above it.
//!
//! Everything a device says is input. The parsing of what it says lives in
//! `jk-core`, where it is tested on the host; this module maps registers,
//! shares memory and waits for interrupts.

use alloc::sync::Arc;
use alloc::vec::Vec;

use jk_hal::boot::BootInfo;
use jk_hal::sync::{Once, SpinLock};

use crate::klog;

pub mod balloon;
pub mod blk;
pub mod net;
pub mod p9;
pub mod pci;
pub mod port;
pub mod selftest;
pub mod virtio;
pub mod vsock;

pub type Handler = Arc<dyn Fn() + Send + Sync>;

/// Two streams of bytes to the host, which the control channel runs
/// over: the console port of the contract, or a vsock connection.
pub trait Stream: Send + Sync {
    /// Appends to `out` what the host has sent, waiting for some until
    /// `deadline` (nanoseconds since boot; `None` for ever). `Ok(0)` when
    /// the time passed first.
    fn receive(&self, out: &mut Vec<u8>, deadline: Option<u64>) -> Result<usize, port::Closed>;
    /// Sends `bytes`, whole, and waits until the host has taken them.
    fn send(&self, bytes: &[u8]) -> Result<(), port::Closed>;
    /// Gives the stream up: whoever waits on it stops.
    fn close(&self);
}

/// Devices that may share one wired interrupt.
const SHARED_MAX: usize = 8;

/// Who handles each device interrupt. A few entries, searched in order.
static HANDLERS: SpinLock<Vec<(u32, Handler)>> = SpinLock::new(Vec::new());

/// Calls `handler` each time interrupt `irq` arrives. It runs with
/// interrupts off and must not sleep. An interrupt that is a wire may
/// have several handlers, one per device on the wire: each finds out
/// from its device whether the interrupt is its own.
pub fn on_interrupt(irq: u32, handler: Handler) {
    HANDLERS.lock().push((irq, handler));
}

/// A device interrupt arrived.
pub fn interrupt(irq: u32) {
    // Copied out, without allocating: a handler may wake threads, and
    // is called without the table locked.
    let mut handlers: [Option<Handler>; SHARED_MAX] = [const { None }; SHARED_MAX];
    {
        let table = HANDLERS.lock();
        let found = table.iter().filter(|(n, _)| *n == irq);
        for (slot, (_, handler)) in handlers.iter_mut().zip(found) {
            *slot = Some(handler.clone());
        }
    }
    if handlers[0].is_none() {
        klog!("unexpected interrupt {irq}");
    }
    for handler in handlers.iter().flatten() {
        handler();
    }
}

/// The disks, in slot order: the first is the root disk.
static DISKS: Once<Vec<Arc<blk::Disk>>> = Once::new();

pub fn disks() -> &'static [Arc<blk::Disk>] {
    DISKS.get().map_or(&[], |d| d.as_slice())
}

/// The folders the host shares, in slot order.
static SHARES: Once<Vec<Arc<p9::Channel>>> = Once::new();

pub fn shares() -> &'static [Arc<p9::Channel>] {
    SHARES.get().map_or(&[], |s| s.as_slice())
}

/// Finds the devices of the machine and starts a driver for each one this
/// kernel knows. Called once by the boot CPU; a device that cannot be
/// driven is reported and left alone.
pub fn init(boot: &BootInfo) {
    let mut disks = Vec::new();
    let mut shares = Vec::new();
    let mut control = false;
    let mut vsock = None;
    if let Some(host) = boot.pci {
        let bus: &'static pci::Bus =
            alloc::boxed::Box::leak(alloc::boxed::Box::new(pci::Bus::new(host)));
        for function in bus.scan() {
            let Some(kind) = function.config.virtio_type() else {
                continue;
            };
            let slot = function.slot;
            match kind {
                virtio::TYPE_BLOCK => match blk::Disk::start(bus, function) {
                    Ok(disk) => {
                        klog!(
                            "disk {}: slot {slot}, {} MiB{}",
                            disks.len(),
                            disk.sectors() >> 11,
                            if disk.is_read_only() {
                                ", read-only"
                            } else {
                                ""
                            }
                        );
                        disks.push(disk);
                    }
                    Err(e) => klog!("virtio-blk in slot {slot}: {e:?}"),
                },
                // The control channel is the first console device, and
                // the only one: the contract puts no other.
                virtio::TYPE_CONSOLE if !control => match port::Port::start(bus, function) {
                    Ok(port) => {
                        control = true;
                        crate::control::attach(port);
                    }
                    Err(e) => klog!("virtio-console in slot {slot}: {e:?}"),
                },
                virtio::TYPE_NET => match net::Nic::start(bus, function) {
                    Ok(nic) => crate::net::attach(nic),
                    Err(e) => klog!("virtio-net in slot {slot}: {e:?}"),
                },
                virtio::TYPE_9P => match p9::Channel::start(bus, function) {
                    Ok(channel) => {
                        klog!("folder {:?} of the host: slot {slot}", channel.tag());
                        shares.push(channel);
                    }
                    Err(e) => klog!("virtio-9p in slot {slot}: {e:?}"),
                },
                virtio::TYPE_BALLOON => {
                    if let Err(e) = balloon::start(bus, function) {
                        klog!("virtio-balloon in slot {slot}: {e:?}");
                    }
                }
                // The control channel when there is no console: kept for
                // after the scan, which may find one in a later slot.
                virtio::TYPE_VSOCK if vsock.is_none() => vsock = Some(function),
                // Drivers of later phases.
                _ => {}
            }
        }
        if !control && let Some(function) = vsock {
            let slot = function.slot;
            match vsock::Socket::start(bus, function) {
                Ok(socket) => crate::control::attach(socket),
                Err(e) => klog!("virtio-vsock in slot {slot}: {e:?}"),
            }
        }
    }
    DISKS.call_once(|| disks);
    SHARES.call_once(|| shares);
}
