//! ARM64: the `virt`-style machine of the contract (GICv3, PL011, PSCI,
//! generic timer, device tree).

use core::arch::{asm, global_asm};
use core::cell::Cell;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::addr::{KERNEL_BASE, PHYS_OFFSET};
use crate::boot::Regions;
use crate::paging::Prot;
use crate::sync::Once;

mod gic;
pub(crate) mod idregs;
mod start;
mod trap;

pub use trap::TrapFrame;

global_asm!(include_str!("boot.s"), options(raw));
global_asm!(include_str!("trap.s"), options(raw));
global_asm!(include_str!("vdso.s"), options(raw));

/// Physical address the gigabyte at `KERNEL_BASE` maps.
pub(crate) const KERNEL_PHYS_BASE: u64 = 0x4000_0000;
/// Largest level a leaf mapping may sit at: 1 GiB blocks.
pub(crate) fn max_leaf_level() -> usize {
    2
}
/// User mappings have a root of their own (TTBR0).
pub(crate) const USER_ROOT_ENTRIES: usize = 512;

/// Physical address of a symbol of the kernel image.
pub(crate) fn image_phys(va: usize) -> u64 {
    (va - KERNEL_BASE) as u64 + KERNEL_PHYS_BASE
}

// ------------------------------------------------------------ page tables

const VALID: u64 = 1 << 0;
const TABLE: u64 = 1 << 1;
const ATTR_DEVICE: u64 = 1 << 2;
const AP_USER: u64 = 1 << 6;
const AP_RO: u64 = 1 << 7;
const SH_INNER: u64 = 3 << 8;
const AF: u64 = 1 << 10;
const NG: u64 = 1 << 11;
const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;
const ADDR_MASK: u64 = 0x0000_ffff_ffff_f000;

pub(crate) fn pte_table(pa: u64, _user: bool) -> u64 {
    pa | VALID | TABLE
}

pub(crate) fn pte_leaf(pa: u64, prot: Prot, level: usize) -> u64 {
    let mut e = pa | VALID | AF | if level == 0 { TABLE } else { 0 };
    e |= if prot.contains(Prot::DEVICE) {
        ATTR_DEVICE
    } else {
        SH_INNER
    };
    if !prot.contains(Prot::WRITE) {
        e |= AP_RO;
    }
    let exec = prot.contains(Prot::EXEC);
    if prot.contains(Prot::USER) {
        // Never executable by the kernel; not global, so it follows TTBR0.
        e |= AP_USER | NG | PXN | if exec { 0 } else { UXN };
    } else {
        e |= UXN | if exec { 0 } else { PXN };
    }
    e
}

pub(crate) fn pte_present(e: u64) -> bool {
    e & VALID != 0
}

pub(crate) fn pte_is_leaf(e: u64, level: usize) -> bool {
    level == 0 || e & TABLE == 0
}

pub(crate) fn pte_addr(e: u64) -> u64 {
    e & ADDR_MASK
}

pub(crate) fn pte_prot(e: u64) -> Prot {
    let mut p = Prot::READ;
    if e & AP_RO == 0 {
        p = p | Prot::WRITE;
    }
    if e & AP_USER != 0 {
        p = p | Prot::USER;
        if e & UXN == 0 {
            p = p | Prot::EXEC;
        }
    } else if e & PXN == 0 {
        p = p | Prot::EXEC;
    }
    p
}

pub(crate) unsafe fn init_user_root(_root: &mut [u64; 512], _kernel: &[u64; 512]) {}

/// A table with no entries: what TTBR0 points at when no application
/// address space is active.
#[repr(C, align(4096))]
struct EmptyTable([u64; 512]);
static EMPTY_TABLE: EmptyTable = EmptyTable([0; 512]);

fn set_ttbr0(root: u64) {
    // SAFETY: `root` is a valid user root (or the empty table); the kernel
    // runs from TTBR1, so changing TTBR0 cannot unmap running code. All
    // address spaces share ASID 0, hence the local flush.
    unsafe {
        let current: u64;
        asm!("mrs {}, ttbr0_el1", out(reg) current, options(nomem, nostack));
        if current != root {
            asm!("dsb ishst", "msr ttbr0_el1, {}", "isb", "tlbi vmalle1", "dsb nsh", "isb", in(reg) root, options(nostack));
        }
    }
}

pub(crate) fn activate_user(root: u64) {
    set_ttbr0(root);
}

pub(crate) fn activate_kernel_only() {
    set_ttbr0(image_phys(&raw const EMPTY_TABLE as usize));
}

/// Orders prior page-table writes before a parent descriptor or TLB operation
/// makes them visible to the hardware page-table walker (ARMv8 D5.10.2).
pub(crate) fn pte_barrier() {
    // SAFETY: a memory barrier has no memory safety effect; omitting `nomem`
    // also prevents the compiler from moving table stores across it.
    unsafe { asm!("dsb ishst", options(nostack, preserves_flags)) };
}

/// Ensures newly written valid page-table entries are visible to the hardware
/// page-table walker before subsequent instructions access the mapped addresses.
pub(crate) fn pte_publish() {
    // SAFETY: barriers only; omitting `nomem` keeps PTE stores ordered before
    // any subsequent access to the new mapping.
    unsafe { asm!("dsb ishst", "isb", options(nostack, preserves_flags)) };
}

/// Removes one page from the TLB of every CPU.
pub(crate) fn tlb_flush_page(va: usize) {
    // SAFETY: a TLB invalidation has no memory safety effect.
    unsafe {
        asm!("dsb ishst", "tlbi vae1is, {}", "dsb ish", "isb", in(reg) (va >> 12) as u64, options(nostack))
    };
}

/// Makes the instructions now in frame `pa` the ones a CPU fetches from
/// it: cleans the data cache to the point of unification and invalidates
/// the instruction cache for the page. An ARMv8.0 core such as the
/// Cortex-A72 keeps the two apart, and would run what was there before
/// the kernel wrote the page; a core whose CTR_EL0 says both are
/// coherent (DIC, IDC) needs nothing.
pub(crate) fn sync_icache(pa: u64) {
    let ctr: u64;
    // SAFETY: reading the cache type register.
    unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags)) };
    let (idc, dic) = (ctr & (1 << 28) != 0, ctr & (1 << 29) != 0);
    let start = crate::addr::PhysAddr(pa).as_ptr::<u8>() as usize;
    let end = start + crate::addr::PAGE_SIZE;
    if !idc {
        let line = 4 << (ctr >> 16 & 0xf);
        for at in (start..end).step_by(line) {
            // SAFETY: cleaning a cache line of RAM changes no data.
            unsafe { asm!("dc cvau, {}", in(reg) at, options(nostack, preserves_flags)) };
        }
        // SAFETY: a barrier.
        unsafe { asm!("dsb ish", options(nostack, preserves_flags)) };
    }
    if !dic {
        if ctr >> 14 & 3 == 0b11 {
            // Physically indexed: invalidating by this alias reaches the
            // lines of the user's address too.
            let line = 4 << (ctr & 0xf);
            for at in (start..end).step_by(line) {
                // SAFETY: invalidating instruction cache lines.
                unsafe { asm!("ic ivau, {}", in(reg) at, options(nostack, preserves_flags)) };
            }
        } else {
            // SAFETY: as above, for the whole cache of every CPU.
            unsafe { asm!("ic ialluis", options(nostack, preserves_flags)) };
        }
        // SAFETY: barriers; other CPUs synchronise at their next return
        // to user mode, which is a context synchronisation event.
        unsafe { asm!("dsb ish", "isb", options(nostack, preserves_flags)) };
    }
}

/// Empties the TLB of every CPU.
pub(crate) fn tlb_flush_all() {
    // SAFETY: as above.
    unsafe {
        asm!(
            "dsb ishst",
            "tlbi vmalle1is",
            "dsb ish",
            "isb",
            options(nostack)
        )
    };
}

static RAM: Once<Regions> = Once::new();

pub(crate) fn is_ram(start: u64, end: u64) -> bool {
    RAM.get().is_some_and(|ram| {
        ram.as_slice()
            .iter()
            .any(|r| start < r.end && r.start < end)
    })
}

// ------------------------------------------------------------- CPU state

/// Per-CPU architecture state.
pub(crate) struct ArchCpu {
    /// This CPU's affinity value, as PSCI and the GIC take it.
    pub mpidr: Cell<u64>,
}

impl ArchCpu {
    pub(crate) const fn new() -> Self {
        Self {
            mpidr: Cell::new(0),
        }
    }
}

pub(crate) fn percpu_ptr() -> usize {
    let v: usize;
    // SAFETY: reading a system register the kernel owns.
    unsafe { asm!("mrs {}, tpidr_el1", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

pub(crate) fn irqs_enabled() -> bool {
    let daif: u64;
    // SAFETY: reading the interrupt mask.
    unsafe { asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack, preserves_flags)) };
    daif & (1 << 7) == 0
}

pub(crate) fn irq_enable() {
    // SAFETY: unmasking interrupts is what the caller asked for.
    unsafe { asm!("msr daifclr, #2", options(nomem, nostack, preserves_flags)) };
}

pub(crate) fn irq_disable() {
    // SAFETY: masking interrupts cannot break memory safety.
    unsafe { asm!("msr daifset, #2", options(nomem, nostack, preserves_flags)) };
}

pub(crate) fn wait_for_interrupt() {
    // SAFETY: WFI returns when an interrupt is pending even while masked, so
    // no wake-up can be lost between the caller's check and the wait.
    unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) };
}

pub(crate) fn spin_wait() {
    core::hint::spin_loop();
}

pub(crate) fn halt() -> ! {
    irq_disable();
    loop {
        wait_for_interrupt();
    }
}

// ---------------------------------------------------------------- console

/// Virtual address of the PL011. Starts at the contract's address, reached
/// through the boot tables' device mapping.
static UART: AtomicUsize = AtomicUsize::new(PHYS_OFFSET + 0x0900_0000);

pub(crate) fn console_putc(byte: u8) {
    let base = UART.load(Ordering::Relaxed) as *mut u32;
    // SAFETY: `base` is the mapped PL011: data register at 0, flags at 0x18.
    unsafe {
        while mmio_read32(base.byte_add(0x18)) & (1 << 5) != 0 {
            core::hint::spin_loop();
        }
        mmio_write32(base, u32::from(byte));
    }
}

// Device accesses use base-register addressing with no writeback and one
// register: the only forms for which the CPU reports a decoded syndrome
// (ISV) to the hypervisor. Left to the compiler, a loop over registers can
// become a post-indexed access that Hypervisor.framework cannot emulate.
macro_rules! mmio_access {
    ($read:ident, $write:ident, $ty:ty, $load:literal, $store:literal, $reg:literal) => {
        pub(crate) unsafe fn $read(ptr: *const $ty) -> $ty {
            let v: u64;
            // SAFETY: the caller passes a mapped device register.
            unsafe { asm!(concat!($load, " {v", $reg, "}, [{p}]"), v = out(reg) v, p = in(reg) ptr, options(nostack, preserves_flags, readonly)) };
            v as $ty
        }
        pub(crate) unsafe fn $write(ptr: *mut $ty, value: $ty) {
            // SAFETY: the caller passes a mapped device register.
            unsafe { asm!(concat!($store, " {v", $reg, "}, [{p}]"), v = in(reg) u64::from(value), p = in(reg) ptr, options(nostack, preserves_flags)) };
        }
    };
}
mmio_access!(mmio_read8, mmio_write8, u8, "ldrb", "strb", ":w");
mmio_access!(mmio_read16, mmio_write16, u16, "ldrh", "strh", ":w");
mmio_access!(mmio_read32, mmio_write32, u32, "ldr", "str", ":w");
mmio_access!(mmio_read64, mmio_write64, u64, "ldr", "str", ":x");

// ------------------------------------------------------------------ time

static COUNTER_BASE: AtomicU64 = AtomicU64::new(0);
/// `(10^9 << 32) / frequency`: nanoseconds per tick, 32.32 fixed point.
static NS_PER_TICK: AtomicU64 = AtomicU64::new(0);
static TICKS_PER_SEC: AtomicU64 = AtomicU64::new(1);

fn counter() -> u64 {
    let v: u64;
    // SAFETY: reading the virtual counter.
    unsafe { asm!("mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

pub(crate) fn init_time() {
    let freq: u64;
    // SAFETY: reading the counter frequency.
    unsafe { asm!("mrs {}, cntfrq_el0", out(reg) freq, options(nomem, nostack, preserves_flags)) };
    assert!(freq > 0, "CNTFRQ_EL0 is zero");
    TICKS_PER_SEC.store(freq, Ordering::Relaxed);
    NS_PER_TICK.store(
        ((1_000_000_000u128 << 32) / u128::from(freq)) as u64,
        Ordering::Relaxed,
    );
    COUNTER_BASE.store(counter(), Ordering::Relaxed);
}

pub(crate) fn clock_parameters() -> (u64, u64) {
    (
        COUNTER_BASE.load(Ordering::Relaxed),
        NS_PER_TICK.load(Ordering::Relaxed),
    )
}

unsafe extern "C" {
    static jk_vdso_text: u8;
    static jk_vdso_clock_gettime: u8;
    static jk_vdso_gettimeofday: u8;
    static jk_vdso_sigreturn: u8;
    static jk_vdso_text_end: u8;
}

pub(crate) fn vdso_code() -> crate::vdso::Code {
    let at = |label: *const u8| label as usize - &raw const jk_vdso_text as usize;
    let (gettime, gettimeofday, sigreturn, end) = (
        at(&raw const jk_vdso_clock_gettime),
        at(&raw const jk_vdso_gettimeofday),
        at(&raw const jk_vdso_sigreturn),
        at(&raw const jk_vdso_text_end),
    );
    crate::vdso::Code {
        machine: 183,
        version: "LINUX_2.6.39",
        // SAFETY: the labels delimit the vDSO code in the kernel's
        // read-only data, which is never unmapped.
        text: unsafe { core::slice::from_raw_parts(&raw const jk_vdso_text, end) },
        symbols: [
            ("__kernel_clock_gettime", gettime, gettimeofday - gettime),
            (
                "__kernel_gettimeofday",
                gettimeofday,
                sigreturn - gettimeofday,
            ),
            ("__kernel_rt_sigreturn", sigreturn, end - sigreturn),
        ],
        sigreturn,
    }
}

pub(crate) fn now_ns() -> u64 {
    let ticks = counter().wrapping_sub(COUNTER_BASE.load(Ordering::Relaxed));
    ((u128::from(ticks) * u128::from(NS_PER_TICK.load(Ordering::Relaxed))) >> 32) as u64
}

pub(crate) fn set_timer(deadline_ns: Option<u64>) {
    // SAFETY: programming this CPU's virtual timer.
    unsafe {
        match deadline_ns {
            Some(ns) => {
                let ticks = (u128::from(ns) * u128::from(TICKS_PER_SEC.load(Ordering::Relaxed))
                    / 1_000_000_000) as u64;
                let cval = COUNTER_BASE.load(Ordering::Relaxed).wrapping_add(ticks);
                asm!("msr cntv_cval_el0, {}", "msr cntv_ctl_el0, {}", in(reg) cval, in(reg) 1u64, options(nomem, nostack));
            }
            None => asm!("msr cntv_ctl_el0, {}", in(reg) 0u64, options(nomem, nostack)),
        }
    }
}

// ------------------------------------------------------------------ PSCI

/// Whether PSCI calls go through SMC instead of HVC.
static PSCI_SMC: AtomicUsize = AtomicUsize::new(0);

fn psci(function: u64, a1: u64, a2: u64, a3: u64) -> i64 {
    let ret: i64;
    // SAFETY: a PSCI call per the SMC calling convention: x0-x3 in, x0 out,
    // x4-x17 may be clobbered.
    unsafe {
        if PSCI_SMC.load(Ordering::Relaxed) != 0 {
            asm!("smc #0", inout("x0") function => ret, inout("x1") a1 => _, inout("x2") a2 => _, inout("x3") a3 => _,
                 out("x4") _, out("x5") _, out("x6") _, out("x7") _, out("x8") _, out("x9") _, out("x10") _, out("x11") _,
                 out("x12") _, out("x13") _, out("x14") _, out("x15") _, out("x16") _, out("x17") _, options(nostack));
        } else {
            asm!("hvc #0", inout("x0") function => ret, inout("x1") a1 => _, inout("x2") a2 => _, inout("x3") a3 => _,
                 out("x4") _, out("x5") _, out("x6") _, out("x7") _, out("x8") _, out("x9") _, out("x10") _, out("x11") _,
                 out("x12") _, out("x13") _, out("x14") _, out("x15") _, out("x16") _, out("x17") _, options(nostack));
        }
    }
    ret
}

const PSCI_CPU_ON: u64 = 0xc400_0003;
const PSCI_SYSTEM_OFF: u64 = 0x8400_0008;

pub(crate) fn exit(_code: i32) -> ! {
    // PSCI has no exit status: the code travels on the control channel (and
    // on the console line the kernel prints) before this call.
    psci(PSCI_SYSTEM_OFF, 0, 0, 0);
    halt()
}

pub(crate) fn stop_other_cpus() {
    gic::send_sgi_others(gic::SGI_STOP);
}

pub(crate) fn send_resched_ipi(cpu: usize) {
    gic::send_sgi(
        crate::cpu::slot_peek(cpu).arch.mpidr.get(),
        gic::SGI_RESCHED,
    );
}

pub(crate) use gic::{msi_alloc, msi_supported, wired};
pub(crate) use start::start_secondaries;

// ------------------------------------------------------ threads and users

/// User-mode register state the kernel does not use itself and so only
/// saves when it switches threads. The assembly knows this layout.
#[repr(C, align(16))]
pub(crate) struct UserState {
    pub tls: usize,
    fpcr: u32,
    fpsr: u32,
    v: [u128; 32],
}

impl UserState {
    pub(crate) fn new() -> Self {
        Self {
            tls: 0,
            fpcr: 0,
            fpsr: 0,
            v: [0; 32],
        }
    }
}

unsafe extern "C" {
    fn jk_switch_stacks(prev_sp: *mut usize, next_sp: usize);
    fn jk_thread_start();
    fn jk_enter_user(frame: *const TrapFrame, stack_top: usize) -> !;
    fn jk_copy_user(dst: *mut u8, src: *const u8, len: usize) -> usize;
    fn jk_user_load32(addr: *const u32, out: *mut u32) -> usize;
    fn jk_user_cas32(addr: *mut u32, expected: *mut u32, new: u32) -> usize;
    fn jk_fp_save(state: *mut UserState);
    fn jk_fp_restore(state: *const UserState);
}

pub(crate) unsafe fn switch_stacks(prev_sp: *mut usize, next_sp: usize) {
    // SAFETY: the caller (`thread::switch`) owns both contexts.
    unsafe { jk_switch_stacks(prev_sp, next_sp) }
}

/// Builds the frame `jk_switch_stacks` pops the first time a context runs.
pub(crate) unsafe fn init_stack(top: usize, entry: usize, arg: usize) -> usize {
    let sp = (top - 96) as *mut usize;
    // SAFETY: the caller owns the stack; twelve words below its top are in it.
    unsafe {
        core::ptr::write_bytes(sp, 0, 12);
        sp.write(entry); // x19
        sp.add(1).write(arg); // x20
        sp.add(11).write(jk_thread_start as *const () as usize); // x30
    }
    sp as usize
}

pub(crate) unsafe fn save_user_state(state: &mut UserState) {
    // SAFETY: reading this thread's registers into its own state.
    unsafe {
        asm!("mrs {}, tpidr_el0", out(reg) state.tls, options(nomem, nostack, preserves_flags));
        jk_fp_save(state);
    }
}

pub(crate) unsafe fn load_user_state(state: &UserState) {
    // SAFETY: the kernel is built without floating point, so these registers
    // only matter to the user thread being switched in.
    unsafe {
        asm!("msr tpidr_el0, {}", in(reg) state.tls, options(nomem, nostack, preserves_flags));
        jk_fp_restore(state);
    }
}

/// Bytes of the floating-point state in the layout of Linux's
/// `fpsimd_context` after its header: `fpsr`, `fpcr`, `v0`..`v31`.
pub(crate) const FP_IMAGE: usize = 8 + 32 * 16;

pub(crate) fn fp_image_len() -> usize {
    FP_IMAGE
}

pub(crate) fn fp_capture(state: &mut UserState) {
    // SAFETY: reads this thread's own registers into a state it owns.
    unsafe { jk_fp_save(state) }
}

pub(crate) fn fp_install(state: &UserState) {
    // SAFETY: the kernel has no floating-point code, so the registers only
    // matter to the running user thread, which this state is for.
    unsafe { jk_fp_restore(state) }
}

pub(crate) fn fp_write(state: &UserState, out: &mut [u8]) {
    out[0..4].copy_from_slice(&state.fpsr.to_le_bytes());
    out[4..8].copy_from_slice(&state.fpcr.to_le_bytes());
    for (i, v) in state.v.iter().enumerate() {
        out[8 + i * 16..24 + i * 16].copy_from_slice(&v.to_le_bytes());
    }
}

/// Every bit pattern is a valid state: writes to reserved bits of FPCR and
/// FPSR are ignored by the processor.
pub(crate) fn fp_read(state: &mut UserState, bytes: &[u8]) {
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"));
    state.fpsr = word(0);
    state.fpcr = word(4);
    for (i, v) in state.v.iter_mut().enumerate() {
        *v = u128::from_le_bytes(
            bytes[8 + i * 16..24 + i * 16]
                .try_into()
                .expect("sixteen bytes"),
        );
    }
}

pub(crate) fn set_kernel_stack(top: usize) {
    crate::cpu::this().kernel_sp.set(top);
}

pub(crate) fn user_tls() -> usize {
    let value: usize;
    // SAFETY: reads the thread pointer of the running thread.
    unsafe { asm!("mrs {}, tpidr_el0", out(reg) value, options(nomem, nostack, preserves_flags)) };
    value
}

pub(crate) fn set_user_tls(value: usize) {
    // SAFETY: TPIDR_EL0 belongs to the running user thread.
    unsafe { asm!("msr tpidr_el0, {}", in(reg) value, options(nomem, nostack, preserves_flags)) };
}

pub(crate) unsafe fn enter_user(frame: *const TrapFrame, stack_top: usize) -> ! {
    // SAFETY: the caller passes a valid frame and the top of the running
    // thread's kernel stack, and never uses that stack's contents again.
    unsafe { jk_enter_user(frame, stack_top) }
}

/// A number from RNDR (ARMv8.5), if the processor has it.
pub(crate) fn hardware_random() -> Option<u64> {
    let isar0: u64;
    // SAFETY: reading an identification register has no effect.
    unsafe { asm!("mrs {}, id_aa64isar0_el1", out(reg) isar0, options(nomem, nostack)) };
    if isar0 >> 60 == 0 {
        return None;
    }
    let (value, failed): (u64, u64);
    // SAFETY: the identification register says RNDR (s3_3_c2_c4_0)
    // exists; it sets the Z flag when it has no number to give.
    unsafe {
        asm!("mrs {v}, s3_3_c2_c4_0", "cset {f}, eq", v = out(reg) value, f = out(reg) failed, options(nomem, nostack))
    };
    (failed == 0).then_some(value)
}

pub(crate) unsafe fn copy_user(dst: *mut u8, src: *const u8, len: usize) -> usize {
    // SAFETY: the caller checked the user range; faults are fixed up.
    unsafe { jk_copy_user(dst, src, len) }
}

pub(crate) unsafe fn user_load32(addr: *const u32, out: &mut u32) -> usize {
    // SAFETY: the caller checked the user address; faults are fixed up.
    unsafe { jk_user_load32(addr, out) }
}

pub(crate) unsafe fn user_cas32(addr: *mut u32, expected: &mut u32, new: u32) -> usize {
    // SAFETY: the caller checked the user address; faults are fixed up.
    unsafe { jk_user_cas32(addr, expected, new) }
}

/// Calls `f` with each return address on the kernel stack, innermost first.
pub fn backtrace(mut f: impl FnMut(usize)) {
    let mut fp: usize;
    // SAFETY: reading the frame pointer.
    unsafe { asm!("mov {}, x29", out(reg) fp, options(nomem, nostack, preserves_flags)) };
    for _ in 0..64 {
        // Frame records are only followed inside kernel memory and upwards.
        if fp < KERNEL_BASE.min(crate::addr::KSTACK_BASE) || !fp.is_multiple_of(16) {
            break;
        }
        // SAFETY: `fp` is an aligned kernel address holding {previous fp, lr}
        // as long as the code was built with frame pointers; a bad chain can
        // only yield wrong addresses or stop the walk.
        let (next, lr) = unsafe { (*(fp as *const usize), *((fp + 8) as *const usize)) };
        if lr == 0 {
            break;
        }
        f(lr);
        if next <= fp {
            break;
        }
        fp = next;
    }
}
