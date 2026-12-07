//! The local APIC: interrupt delivery, inter-processor interrupts and the
//! per-CPU timer.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::{TSC_KHZ, cpuid, features, rdmsr, rdtsc, tsc_at, wrmsr};
use crate::addr::PhysAddr;
use crate::paging::Mmio;
use crate::sync::Once;

/// Vectors handed to devices: above the exceptions and the legacy range,
/// below the kernel's own.
const VECTOR_DEVICES: core::ops::Range<u32> = 0x40..0xf0;
static NEXT_DEVICE_VECTOR: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(VECTOR_DEVICES.start);

/// Allocates a message-signalled interrupt: a vector of the boot CPU.
/// The local APIC takes messages on every machine this kernel runs on.
pub(crate) fn msi_supported() -> bool {
    true
}

/// The contract's x86_64 machine has no interrupt controller for wires.
pub(crate) fn wired(_slot: u8, _pin: u8) -> Option<u32> {
    None
}

pub(crate) fn msi_alloc() -> Option<crate::irq::Msi> {
    let vector = NEXT_DEVICE_VECTOR
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |next| {
            (next < VECTOR_DEVICES.end).then_some(next + 1)
        })
        .ok()?;
    // The message is the destination CPU in the address and the vector,
    // fixed delivery and edge triggered, in the data.
    let apic_id = crate::cpu::slot_peek(0).arch.apic_id.get();
    (apic_id < 256).then_some(crate::irq::Msi {
        irq: vector,
        address: 0xfee0_0000 | u64::from(apic_id) << 12,
        data: vector,
    })
}

pub(crate) const VECTOR_TIMER: u64 = 0xf0;
pub(crate) const VECTOR_RESCHED: u64 = 0xf1;
pub(crate) const VECTOR_TLB: u64 = 0xf2;
pub(crate) const VECTOR_STOP: u64 = 0xf3;
pub(crate) const VECTOR_SPURIOUS: u64 = 0xff;

const REG_ID: u32 = 0x20;
const REG_TPR: u32 = 0x80;
const REG_EOI: u32 = 0xb0;
const REG_SVR: u32 = 0xf0;
const REG_ICR: u32 = 0x300;
const REG_ICR_HIGH: u32 = 0x310;
const REG_LVT_TIMER: u32 = 0x320;
const REG_LVT_LINT0: u32 = 0x350;
const REG_LVT_LINT1: u32 = 0x360;
const REG_LVT_ERROR: u32 = 0x370;
const REG_TIMER_INITIAL: u32 = 0x380;
const REG_TIMER_CURRENT: u32 = 0x390;
const REG_TIMER_DIVIDE: u32 = 0x3e0;

const MSR_APIC_BASE: u32 = 0x1b;
const MSR_X2APIC: u32 = 0x800;
const MSR_TSC_DEADLINE: u32 = 0x6e0;
const LVT_MASKED: u64 = 1 << 16;
const LVT_DELIVER_NMI: u64 = 0b100 << 8;

/// The memory-mapped registers, when the CPU has no x2APIC.
static XAPIC: Once<Mmio> = Once::new();
static X2APIC: AtomicBool = AtomicBool::new(false);
static TSC_DEADLINE: AtomicBool = AtomicBool::new(false);
/// Timer ticks per millisecond, for the one-shot mode.
static TIMER_KHZ: AtomicU64 = AtomicU64::new(0);

fn read(reg: u32) -> u64 {
    if X2APIC.load(Ordering::Relaxed) {
        // SAFETY: x2APIC mode is on, so the register MSRs exist.
        unsafe { rdmsr(MSR_X2APIC + (reg >> 4)) }
    } else {
        u64::from(
            XAPIC
                .get()
                .expect("APIC not mapped")
                .read::<u32>(reg as usize),
        )
    }
}

fn write(reg: u32, value: u64) {
    if X2APIC.load(Ordering::Relaxed) {
        // SAFETY: as in `read`.
        unsafe { wrmsr(MSR_X2APIC + (reg >> 4), value) }
    } else {
        XAPIC
            .get()
            .expect("APIC not mapped")
            .write::<u32>(reg as usize, value as u32);
    }
}

/// Enables the local APIC of the running CPU and returns its id.
pub(crate) fn init_cpu() -> u32 {
    // SAFETY: the APIC base MSR exists on every x86_64 CPU.
    let base = unsafe { rdmsr(MSR_APIC_BASE) };
    if features().x2apic {
        // SAFETY: enabling x2APIC mode, which CPUID says the CPU has.
        unsafe { wrmsr(MSR_APIC_BASE, base | (1 << 11) | (1 << 10)) };
        X2APIC.store(true, Ordering::Relaxed);
    } else {
        // SAFETY: enabling the APIC in its memory-mapped mode.
        unsafe { wrmsr(MSR_APIC_BASE, base | (1 << 11)) };
        XAPIC.call_once(|| Mmio::map(PhysAddr(base & 0xf_ffff_f000), 0x1000));
    }
    write(REG_TPR, 0);
    // Enabled before any entry of the local vector table is written: while
    // the APIC is disabled by software every such write comes out masked
    // (SDM 11.4.7.2), and a CPU that starts from reset, as one does under
    // a VMM without firmware, has it disabled. The timer's entry, written
    // once below, would then stay masked and the timer never fire.
    write(REG_SVR, 0x100 | VECTOR_SPURIOUS);
    write(REG_LVT_LINT0, LVT_MASKED);
    // LINT1 delivers an NMI, as on a PC: that is how a VMM asks a guest
    // that stopped making progress for its state (QEMU's `nmi`).
    write(REG_LVT_LINT1, LVT_DELIVER_NMI);
    write(REG_LVT_ERROR, LVT_MASKED);
    // With a TSC deadline the timer's entry is written here, once: it
    // never changes, and writing it with every deadline was a second
    // visit to the hypervisor each time. Without a deadline set, the
    // timer does not fire.
    if features().tsc_deadline {
        write(REG_LVT_TIMER, VECTOR_TIMER | (0b10 << 17));
        // A masked entry here is a machine whose threads never wake from
        // a sleep: better said now, once per CPU, than found as a hang.
        assert!(
            read(REG_LVT_TIMER) & LVT_MASKED == 0,
            "the APIC timer's entry came out masked"
        );
    } else {
        write(REG_LVT_TIMER, LVT_MASKED);
    }
    let id = read(REG_ID);
    if X2APIC.load(Ordering::Relaxed) {
        id as u32
    } else {
        (id >> 24) as u32
    }
}

/// Finds out how the timer counts. Boot CPU only, after `init_cpu` and
/// after the TSC frequency is known.
pub(crate) fn init_timer() {
    if features().tsc_deadline {
        TSC_DEADLINE.store(true, Ordering::Relaxed);
        return;
    }
    // The hypervisor leaf of the contract gives the bus frequency; without
    // it, count against the TSC for 10 ms.
    let mut khz = 0;
    if cpuid(1, 0)[2] & (1 << 31) != 0 && cpuid(0x4000_0000, 0)[0] >= 0x4000_0010 {
        khz = u64::from(cpuid(0x4000_0010, 0)[1]) / 16;
    }
    write(REG_TIMER_DIVIDE, 0x3); // divide by 16
    if khz == 0 {
        write(REG_TIMER_INITIAL, 0xffff_ffff);
        let end = rdtsc() + TSC_KHZ.load(Ordering::Relaxed) * 10;
        while rdtsc() < end {
            core::hint::spin_loop();
        }
        khz = (0xffff_ffff - read(REG_TIMER_CURRENT)) / 10;
        write(REG_TIMER_INITIAL, 0);
    }
    TIMER_KHZ.store(khz.max(1), Ordering::Relaxed);
}

/// Arms or disarms the timer of the running CPU.
pub(crate) fn set_timer(deadline_ns: Option<u64>) {
    if TSC_DEADLINE.load(Ordering::Relaxed) {
        // A deadline of zero disarms; one in the past fires at once.
        let tsc = deadline_ns.map_or(0, |ns| tsc_at(ns).max(1));
        // SAFETY: the TSC deadline MSR exists (CPUID said so).
        unsafe { wrmsr(MSR_TSC_DEADLINE, tsc) };
        return;
    }
    match deadline_ns {
        Some(ns) => {
            let delta = ns.saturating_sub(super::now_ns());
            let ticks = (u128::from(delta) * u128::from(TIMER_KHZ.load(Ordering::Relaxed))
                / 1_000_000) as u64;
            write(REG_TIMER_DIVIDE, 0x3);
            write(REG_LVT_TIMER, VECTOR_TIMER);
            write(REG_TIMER_INITIAL, ticks.clamp(1, 0xffff_ffff));
        }
        None => {
            write(REG_LVT_TIMER, LVT_MASKED);
            write(REG_TIMER_INITIAL, 0);
        }
    }
}

/// Signals the end of the interrupt being handled.
pub(crate) fn end_of_interrupt() {
    write(REG_EOI, 0);
}

fn send(icr_low: u64, apic_id: u32) {
    if X2APIC.load(Ordering::Relaxed) {
        write(REG_ICR, (u64::from(apic_id) << 32) | icr_low);
    } else {
        write(REG_ICR_HIGH, u64::from(apic_id) << 24);
        write(REG_ICR, icr_low);
        while read(REG_ICR) & (1 << 12) != 0 {
            core::hint::spin_loop();
        }
    }
}

/// Sends interrupt `vector` to the CPU with APIC id `apic_id`.
pub(crate) fn send_ipi(apic_id: u32, vector: u64) {
    send(vector, apic_id);
}

/// Sends interrupt `vector` to every CPU but this one.
pub(crate) fn send_ipi_others(vector: u64) {
    send(vector | (0b11 << 18), 0);
}

/// Resets the CPU with APIC id `apic_id` (INIT).
pub(crate) fn send_init(apic_id: u32) {
    send(0x4500, apic_id);
}

/// Starts the CPU with APIC id `apic_id` in real mode at `page << 12`.
pub(crate) fn send_startup(apic_id: u32, page: u8) {
    send(0x4600 | u64::from(page), apic_id);
}
