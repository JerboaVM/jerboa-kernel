//! The interrupt controller: a GICv3 (distributor, per-CPU redistributor
//! and the system register CPU interface) or, where the host cannot give a
//! guest a GICv3 (a GIC-400 such as the Raspberry Pi's), a GICv2: the same
//! distributor without affinity routing, and a CPU interface in memory.
//! The device tree says which (contract, machine.md 2.2).

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

use crate::addr::PhysAddr;
use crate::paging::Mmio;
use crate::sync::Once;

/// Software interrupt that makes a CPU look at its reschedule request.
pub(crate) const SGI_RESCHED: u32 = 0;
/// Software interrupt that stops a CPU for good.
pub(crate) const SGI_STOP: u32 = 1;
/// The virtual timer.
pub(crate) const PPI_TIMER: u32 = 27;

const GICD_CTLR: usize = 0x0000;
const GICD_TYPER: usize = 0x0004;
const GICD_IGROUPR: usize = 0x0080;
const GICD_ISENABLER: usize = 0x0100;
const GICD_IPRIORITYR: usize = 0x0400;
const GICD_ITARGETSR: usize = 0x0800;
const GICD_ICFGR: usize = 0x0c00;
const GICD_SGIR: usize = 0x0f00;
const GICD_IROUTER: usize = 0x6000;

const GICC_CTLR: usize = 0x000;
const GICC_PMR: usize = 0x004;
const GICC_BPR: usize = 0x008;
const GICC_IAR: usize = 0x00c;
const GICC_EOIR: usize = 0x010;

const GICR_FRAME: usize = 0x2_0000;
const GICR_TYPER: usize = 0x0008;
const GICR_WAKER: usize = 0x0014;
const GICR_SGI: usize = 0x1_0000;

static GICD: Once<Mmio> = Once::new();
static GICR: Once<Mmio> = Once::new();
/// The GICv2 CPU interface; mapped only on a GICv2.
static GICC: Once<Mmio> = Once::new();
/// Set once, before any CPU takes an interrupt.
static V2: AtomicBool = AtomicBool::new(false);

/// Which GIC the device tree describes, and where.
pub(crate) enum Kind {
    V3 {
        dist: u64,
        redist: u64,
        redist_len: usize,
    },
    V2 {
        dist: u64,
        cpu: u64,
    },
}

/// A GICv2 addresses a CPU by the number of its CPU interface, not by its
/// affinity. Each CPU reads its own from the distributor and records it
/// here beside its affinity, for those who send it software interrupts.
const V2_CPUS: usize = 8;
static V2_MPIDR: [AtomicU64; V2_CPUS] = [const { AtomicU64::new(u64::MAX) }; V2_CPUS];
static V2_MASK: [AtomicU8; V2_CPUS] = [const { AtomicU8::new(0) }; V2_CPUS];

fn v2() -> bool {
    V2.load(Ordering::Relaxed)
}

macro_rules! sysreg_write {
    ($name:literal, $value:expr) => {{
        let v: u64 = $value;
        // SAFETY: writing a GIC CPU interface register this CPU owns.
        unsafe { asm!(concat!("msr ", $name, ", {}"), in(reg) v, options(nomem, nostack, preserves_flags)) };
    }};
}

fn mpidr() -> u64 {
    let v: u64;
    // SAFETY: reading the CPU's identity.
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v & 0xff_00ff_ffff
}

/// This CPU's affinity value.
pub(crate) fn this_mpidr() -> u64 {
    mpidr()
}

/// Maps the controller and sets up what is shared by all CPUs.
pub(crate) fn init(kind: Kind) {
    match kind {
        Kind::V3 {
            dist,
            redist,
            redist_len,
        } => init_v3(dist, redist, redist_len),
        Kind::V2 { dist, cpu } => init_v2(dist, cpu),
    }
}

fn init_v3(dist: u64, redist: u64, redist_len: usize) {
    let d = GICD.call_once(|| Mmio::map(PhysAddr(dist), 0x1_0000));
    GICR.call_once(|| Mmio::map(PhysAddr(redist), redist_len));
    // Affinity routing, group 1 enabled.
    d.write::<u32>(GICD_CTLR, (1 << 4) | (1 << 1));
    let lines = 32 * ((d.read::<u32>(GICD_TYPER) as usize & 0x1f) + 1);
    let boot = mpidr();
    for intid in (32..lines.min(1020)).step_by(32) {
        d.write::<u32>(GICD_IGROUPR + intid / 8, u32::MAX);
    }
    for intid in 32..lines.min(1020) {
        d.write::<u8>(GICD_IPRIORITYR + intid, 0xa0);
        d.write::<u64>(GICD_IROUTER + intid * 8, boot);
    }
}

fn init_v2(dist: u64, cpu: u64) {
    V2.store(true, Ordering::Relaxed);
    let d = GICD.call_once(|| Mmio::map(PhysAddr(dist), 0x1000));
    GICC.call_once(|| Mmio::map(PhysAddr(cpu), 0x2000));
    d.write::<u32>(GICD_CTLR, 0);
    let lines = 32 * ((d.read::<u32>(GICD_TYPER) as usize & 0x1f) + 1);
    // Shared interrupts go to the boot CPU, as on a GICv3. The first
    // eight target registers are banked: each CPU reads its own interface.
    let boot = own_mask(d);
    for intid in 32..lines.min(1020) {
        d.write::<u8>(GICD_IPRIORITYR + intid, 0xa0);
        d.write::<u8>(GICD_ITARGETSR + intid, boot);
    }
    // Every interrupt stays in the group it resets to, which a guest
    // without security extensions sees as group 0: bit 0 enables it, here
    // and in each CPU interface, and it arrives as an IRQ.
    d.write::<u32>(GICD_CTLR, 1);
}

/// The bit of this CPU's interface, from the banked target registers of
/// its private interrupts. A GIC with one CPU interface has nowhere else
/// to send anything and reads them as zero (GIC architecture 4.3.12): it
/// is interface 0.
fn own_mask(d: &Mmio) -> u8 {
    let mask = (0..8).fold(0, |mask, i| mask | d.read::<u8>(GICD_ITARGETSR + i));
    if mask == 0 { 1 } else { mask }
}

/// Sets up the redistributor and CPU interface of the running CPU.
pub(crate) fn init_cpu() {
    if v2() {
        init_cpu_v2();
    } else {
        init_cpu_v3();
    }
}

fn init_cpu_v2() {
    let d = GICD.get().expect("GIC not mapped");
    let c = GICC.get().expect("GIC not mapped");
    let mask = own_mask(d);
    assert!(
        mask.is_power_of_two(),
        "GICv2: no CPU interface for this CPU"
    );
    let slot = mask.trailing_zeros() as usize;
    V2_MASK[slot].store(mask, Ordering::Relaxed);
    V2_MPIDR[slot].store(mpidr(), Ordering::Release);
    // The software interrupts and the timer, on this CPU's banked lines.
    for intid in 0..32 {
        d.write::<u8>(GICD_IPRIORITYR + intid, 0xa0);
    }
    d.write::<u32>(GICD_ISENABLER, 0xffff | (1 << PPI_TIMER));
    c.write::<u32>(GICC_PMR, 0xff);
    c.write::<u32>(GICC_BPR, 0);
    c.write::<u32>(GICC_CTLR, 1);
}

fn init_cpu_v3() {
    let r = GICR.get().expect("GIC not mapped");
    let me = mpidr();
    let affinity = ((me >> 32) & 0xff) << 24 | (me & 0xff_ffff);
    let mut frame = 0;
    loop {
        let typer = r.read::<u64>(frame + GICR_TYPER);
        if typer >> 32 == affinity {
            break;
        }
        assert!(
            typer & (1 << 4) == 0,
            "no GIC redistributor for CPU {me:#x}"
        );
        frame += GICR_FRAME;
    }
    // Wake the redistributor and wait until it says it is awake.
    r.write::<u32>(
        frame + GICR_WAKER,
        r.read::<u32>(frame + GICR_WAKER) & !(1 << 1),
    );
    while r.read::<u32>(frame + GICR_WAKER) & (1 << 2) != 0 {
        core::hint::spin_loop();
    }
    let sgi = frame + GICR_SGI;
    r.write::<u32>(sgi + GICD_IGROUPR, u32::MAX);
    for intid in 0..32 {
        r.write::<u8>(sgi + GICD_IPRIORITYR + intid, 0xa0);
    }
    r.write::<u32>(sgi + GICD_ISENABLER, 0xffff | (1 << PPI_TIMER));

    // System register interface on, all priorities unmasked, group 1 on.
    sysreg_write!("S3_0_C12_C12_5", 0x7); // ICC_SRE_EL1
    // SAFETY: synchronising the system register write above.
    unsafe { asm!("isb", options(nomem, nostack, preserves_flags)) };
    sysreg_write!("S3_0_C4_C6_0", 0xff); // ICC_PMR_EL1
    sysreg_write!("S3_0_C12_C12_3", 0); // ICC_BPR1_EL1
    sysreg_write!("S3_0_C12_C12_4", 0); // ICC_CTLR_EL1
    sysreg_write!("S3_0_C12_C12_7", 1); // ICC_IGRPEN1_EL1
    // SAFETY: as above.
    unsafe { asm!("isb", options(nomem, nostack, preserves_flags)) };
}

/// Enables shared interrupt `intid`, edge or level triggered, on the boot CPU.
pub(crate) fn enable_spi(intid: u32, edge: bool) {
    let d = GICD.get().expect("GIC not mapped");
    let intid = intid as usize;
    let cfg = GICD_ICFGR + (intid / 16) * 4;
    let shift = (intid % 16) * 2 + 1;
    let value = d.read::<u32>(cfg);
    d.write::<u32>(
        cfg,
        if edge {
            value | (1 << shift)
        } else {
            value & !(1 << shift)
        },
    );
    d.write::<u32>(GICD_ISENABLER + (intid / 32) * 4, 1 << (intid % 32));
}

/// The GICv2m frame: its doorbell and the interrupts it can raise.
struct V2m {
    doorbell: u64,
    next: AtomicU32,
    end: u32,
}

static V2M: Once<V2m> = Once::new();

/// Finds out which shared interrupts the GICv2m frame at `base` raises.
pub(crate) fn init_v2m(base: u64) {
    let frame = Mmio::map(PhysAddr(base), 0x1000);
    // MSI_TYPER: the first interrupt and how many.
    let typer = frame.read::<u32>(0x008);
    let (first, count) = (typer >> 16 & 0x3ff, typer & 0x3ff);
    if first < 32 || count == 0 || first + count > 1020 {
        return;
    }
    V2M.call_once(|| V2m {
        doorbell: base + 0x040,
        next: AtomicU32::new(first),
        end: first + count,
    });
}

/// Allocates a message-signalled interrupt.
/// Whether the machine has a frame that turns messages into interrupts.
pub(crate) fn msi_supported() -> bool {
    V2M.get().is_some()
}

/// The four wires of the PCI host, as the `virt` machine and the
/// contract's legacy profile tie them: shared interrupts 3 to 6, by slot
/// and pin.
pub(crate) fn wired(slot: u8, pin: u8) -> Option<u32> {
    if !(1..=4).contains(&pin) {
        return None;
    }
    let intid = 35 + (u32::from(slot) + u32::from(pin) - 1) % 4;
    enable_spi(intid, false);
    Some(intid)
}

pub(crate) fn msi_alloc() -> Option<crate::irq::Msi> {
    let v2m = V2M.get()?;
    let intid = v2m
        .next
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |next| {
            (next < v2m.end).then_some(next + 1)
        })
        .ok()?;
    enable_spi(intid, true);
    Some(crate::irq::Msi {
        irq: intid,
        address: v2m.doorbell,
        data: intid,
    })
}

/// Takes the highest priority pending interrupt: its number, and the
/// value that ends it (on a GICv2 that of a software interrupt carries the
/// CPU that sent it). `None` when nothing is pending.
pub(crate) fn acknowledge() -> Option<(u32, u32)> {
    if let Some(c) = GICC.get() {
        let iar = c.read::<u32>(GICC_IAR);
        let intid = iar & 0x3ff;
        return (intid < 1020).then_some((intid, iar));
    }
    let iar: u64;
    // SAFETY: reading ICC_IAR1_EL1 acknowledges an interrupt for this CPU.
    unsafe {
        asm!("mrs {}, S3_0_C12_C12_0", out(reg) iar, options(nomem, nostack, preserves_flags))
    };
    let intid = (iar & 0xff_ffff) as u32;
    (intid < 1020).then_some((intid, intid))
}

/// Ends the handling of the interrupt `acknowledge` returned `token` for.
pub(crate) fn end(token: u32) {
    if let Some(c) = GICC.get() {
        c.write::<u32>(GICC_EOIR, token);
        return;
    }
    sysreg_write!("S3_0_C12_C12_1", u64::from(token)); // ICC_EOIR1_EL1
}

/// Makes what this CPU wrote before a software interrupt visible to the
/// CPU that takes it: the interrupt is a register write that could
/// otherwise overtake them (a reschedule request, a queued thread).
fn publish() {
    // SAFETY: a barrier; no memory or register is changed.
    unsafe { asm!("dsb ishst", options(nostack, preserves_flags)) };
}

/// Sends software interrupt `sgi` to the CPU with affinity `mpidr`.
pub(crate) fn send_sgi(mpidr: u64, sgi: u32) {
    publish();
    if v2() {
        let mask = (0..V2_CPUS)
            .find(|&i| V2_MPIDR[i].load(Ordering::Acquire) == mpidr)
            .map(|i| V2_MASK[i].load(Ordering::Relaxed));
        // A CPU that has not set up its interface yet takes no interrupt.
        if let Some(mask) = mask {
            sgir(u32::from(mask) << 16 | sgi);
        }
        return;
    }
    let aff3 = (mpidr >> 32) & 0xff;
    let aff2 = (mpidr >> 16) & 0xff;
    let aff1 = (mpidr >> 8) & 0xff;
    let aff0 = mpidr & 0xf;
    sysreg_write!(
        "S3_0_C12_C11_5",
        (aff3 << 48) | (aff2 << 32) | (u64::from(sgi) << 24) | (aff1 << 16) | (1 << aff0)
    );
}

/// Sends software interrupt `sgi` to every CPU but this one.
pub(crate) fn send_sgi_others(sgi: u32) {
    publish();
    if v2() {
        // Target list filter 1: every interface but the sender's.
        sgir(1 << 24 | sgi);
        return;
    }
    sysreg_write!("S3_0_C12_C11_5", (1 << 40) | (u64::from(sgi) << 24));
}

fn sgir(value: u32) {
    GICD.get()
        .expect("GIC not mapped")
        .write::<u32>(GICD_SGIR, value);
}
