//! x86_64: the machine of the contract (PVH boot, LAPIC, ACPI, 16550), with
//! fallbacks for the parts QEMU's `q35` does differently.

use core::arch::{asm, global_asm};
use core::cell::{Cell, UnsafeCell};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::addr::{KERNEL_BASE, KSTACK_BASE};
use crate::boot::Regions;
use crate::cpu;
use crate::paging::Prot;
use crate::sync::Once;

mod apic;
mod start;
mod trap;

pub use trap::TrapFrame;

global_asm!(include_str!("boot.s"), options(att_syntax, raw));
global_asm!(include_str!("trap.s"), options(att_syntax, raw));
global_asm!(include_str!("vdso.s"), options(att_syntax, raw));

/// User mappings live in the lower half of the one root table.
pub(crate) const USER_ROOT_ENTRIES: usize = 256;

/// Physical address of a symbol of the kernel image.
pub(crate) fn image_phys(va: usize) -> u64 {
    (va - KERNEL_BASE) as u64
}

// ------------------------------------------------------- ports and MSRs

pub(crate) unsafe fn outb(port: u16, value: u8) {
    // SAFETY: the caller owns the device behind the port.
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags))
    };
}

pub(crate) unsafe fn inb(port: u16) -> u8 {
    let v: u8;
    // SAFETY: the caller owns the device behind the port.
    unsafe {
        asm!("in al, dx", in("dx") port, out("al") v, options(nomem, nostack, preserves_flags))
    };
    v
}

pub(crate) unsafe fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: the caller names an MSR that exists on this CPU.
    unsafe {
        asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags))
    };
    (u64::from(hi) << 32) | u64::from(lo)
}

pub(crate) unsafe fn wrmsr(msr: u32, value: u64) {
    // SAFETY: the caller names an MSR that exists and a value valid for it.
    unsafe {
        asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32, options(nomem, nostack, preserves_flags));
    }
}

/// `CPUID(leaf, subleaf)` as `[eax, ebx, ecx, edx]`.
pub(crate) fn cpuid(leaf: u32, subleaf: u32) -> [u32; 4] {
    let r = core::arch::x86_64::__cpuid_count(leaf, subleaf);
    [r.eax, r.ebx, r.ecx, r.edx]
}

/// A number from RDSEED, or from RDRAND where there is no RDSEED.
pub(crate) fn hardware_random() -> Option<u64> {
    let rdrand = cpuid(1, 0)[2] & (1 << 30) != 0;
    let rdseed = cpuid(0, 0)[0] >= 7 && cpuid(7, 0)[1] & (1 << 18) != 0;
    // Both may fail for a moment when the generator is drained: try a few
    // times, as the manufacturers recommend.
    for _ in 0..16 {
        let (value, ok): (u64, u8);
        if rdseed {
            // SAFETY: CPUID says the instruction exists; it only writes
            // the two registers named.
            unsafe {
                asm!("rdseed {v}", "setc {ok}", v = out(reg) value, ok = out(reg_byte) ok, options(nomem, nostack))
            };
        } else if rdrand {
            // SAFETY: as above.
            unsafe {
                asm!("rdrand {v}", "setc {ok}", v = out(reg) value, ok = out(reg_byte) ok, options(nomem, nostack))
            };
        } else {
            return None;
        }
        if ok != 0 {
            return Some(value);
        }
        core::hint::spin_loop();
    }
    None
}

/// What this CPU model supports, read once.
pub(crate) struct Features {
    pub x2apic: bool,
    pub tsc_deadline: bool,
    pub xsave: bool,
    pub fsgsbase: bool,
    pub smep: bool,
    pub gb_pages: bool,
    /// XCR0 bits to enable: x87, SSE and what the CPU has of AVX and AVX-512.
    pub xcr0: u64,
}

static FEATURES: Once<Features> = Once::new();

pub(crate) fn features() -> &'static Features {
    FEATURES.call_once(|| {
        let l1 = cpuid(1, 0);
        let l7 = if cpuid(0, 0)[0] >= 7 {
            cpuid(7, 0)
        } else {
            [0; 4]
        };
        let ext = if cpuid(0x8000_0000, 0)[0] >= 0x8000_0001 {
            cpuid(0x8000_0001, 0)
        } else {
            [0; 4]
        };
        let xsave = l1[2] & (1 << 26) != 0;
        let mut xcr0 = 0;
        if xsave {
            let supported = u64::from(cpuid(0xd, 0)[0]);
            xcr0 = 0b11;
            if l1[2] & (1 << 28) != 0 {
                xcr0 |= 0b100;
                if l7[1] & (1 << 16) != 0 {
                    xcr0 |= 0b1110_0000;
                }
            }
            xcr0 &= supported;
        }
        Features {
            x2apic: l1[2] & (1 << 21) != 0,
            tsc_deadline: l1[2] & (1 << 24) != 0,
            xsave,
            fsgsbase: l7[1] & 1 != 0,
            smep: l7[1] & (1 << 7) != 0,
            gb_pages: ext[3] & (1 << 26) != 0,
            xcr0,
        }
    })
}

// ------------------------------------------------------------ page tables

const P: u64 = 1 << 0;
const W: u64 = 1 << 1;
const U: u64 = 1 << 2;
const PWT: u64 = 1 << 3;
const PCD: u64 = 1 << 4;
const A: u64 = 1 << 5;
const D: u64 = 1 << 6;
const PS: u64 = 1 << 7;
const G: u64 = 1 << 8;
const NX: u64 = 1 << 63;
const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

/// Largest level a leaf mapping may sit at.
pub(crate) fn max_leaf_level() -> usize {
    if features().gb_pages { 2 } else { 1 }
}

pub(crate) fn pte_table(pa: u64, user: bool) -> u64 {
    pa | P | W | if user { U } else { 0 }
}

pub(crate) fn pte_leaf(pa: u64, prot: Prot, level: usize) -> u64 {
    // Accessed and dirty are preset: the kernel tracks both itself, and a
    // preset bit saves the CPU a locked update on first use.
    let mut e = pa | P | A | D;
    if level > 0 {
        e |= PS;
    }
    if prot.contains(Prot::WRITE) {
        e |= W;
    }
    e |= if prot.contains(Prot::USER) { U } else { G };
    if !prot.contains(Prot::EXEC) {
        e |= NX;
    }
    if prot.contains(Prot::DEVICE) {
        e |= PCD | PWT;
    }
    e
}

pub(crate) fn pte_present(e: u64) -> bool {
    e & P != 0
}

pub(crate) fn pte_is_leaf(e: u64, level: usize) -> bool {
    level == 0 || e & PS != 0
}

pub(crate) fn pte_addr(e: u64) -> u64 {
    e & ADDR_MASK
}

pub(crate) fn pte_prot(e: u64) -> Prot {
    let mut p = Prot::READ;
    if e & W != 0 {
        p = p | Prot::WRITE;
    }
    if e & U != 0 {
        p = p | Prot::USER;
    }
    if e & NX == 0 {
        p = p | Prot::EXEC;
    }
    p
}

/// Gives a new user root the kernel half every address space shares.
pub(crate) unsafe fn init_user_root(root: &mut [u64; 512], kernel: &[u64; 512]) {
    root[256..].copy_from_slice(&kernel[256..]);
}

fn read_cr3() -> u64 {
    let v: u64;
    // SAFETY: reading CR3.
    unsafe { asm!("mov {}, cr3", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

fn write_cr3(root: u64) {
    // SAFETY: every root holds the kernel half, so the running code stays
    // mapped across the switch.
    unsafe { asm!("mov cr3, {}", in(reg) root, options(nostack, preserves_flags)) };
}

pub(crate) fn activate_user(root: u64) {
    if read_cr3() != root {
        write_cr3(root);
    }
}

pub(crate) fn activate_kernel_only() {
    activate_user(crate::paging::kernel_root());
}

// TLB shootdown: one request at a time, acknowledged by every other CPU.
static SHOOT_LOCK: AtomicBool = AtomicBool::new(false);
static SHOOT_ADDR: AtomicUsize = AtomicUsize::new(0);
static SHOOT_PENDING: AtomicU32 = AtomicU32::new(0);
/// CPUs that take interrupts, as a bit mask.
pub(crate) static ONLINE_MASK: AtomicU32 = AtomicU32::new(0);
const FLUSH_ALL: usize = usize::MAX;

fn flush_local(addr: usize) {
    if addr == FLUSH_ALL {
        // Reloading CR3 drops every non-global entry: all user mappings.
        write_cr3(read_cr3());
    } else {
        // SAFETY: INVLPG has no memory safety effect.
        unsafe { asm!("invlpg [{}]", in(reg) addr, options(nostack, preserves_flags)) };
    }
}

/// Performs the flush another CPU is waiting for, if there is one.
pub(crate) fn service_shootdown() {
    let bit = 1u32 << cpu::id();
    if SHOOT_PENDING.load(Ordering::Acquire) & bit != 0 {
        flush_local(SHOOT_ADDR.load(Ordering::Acquire));
        SHOOT_PENDING.fetch_and(!bit, Ordering::AcqRel);
    }
}

fn shootdown(addr: usize) {
    let irq = cpu::irq_save();
    flush_local(addr);
    let others = ONLINE_MASK.load(Ordering::Acquire) & !(1 << cpu::id());
    if others != 0 {
        while SHOOT_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // The CPU that holds the lock may be waiting for this one.
            service_shootdown();
            core::hint::spin_loop();
        }
        SHOOT_ADDR.store(addr, Ordering::Release);
        SHOOT_PENDING.store(others, Ordering::Release);
        apic::send_ipi_others(apic::VECTOR_TLB);
        while SHOOT_PENDING.load(Ordering::Acquire) != 0 {
            core::hint::spin_loop();
        }
        SHOOT_LOCK.store(false, Ordering::Release);
    }
    cpu::irq_restore(irq);
}

/// Nothing to do: x86 TSO keeps page-table writes ordered for the walker.
pub(crate) fn pte_barrier() {}

/// Nothing to do: x86 TSO keeps new valid PTEs visible to the walker.
pub(crate) fn pte_publish() {}

/// Removes one page from the TLB of every CPU.
pub(crate) fn tlb_flush_page(va: usize) {
    shootdown(va);
}

/// Nothing to do: x86 keeps instruction fetches coherent with stores.
pub(crate) fn sync_icache(_pa: u64) {}

/// Removes every user mapping from the TLB of every CPU.
pub(crate) fn tlb_flush_all() {
    shootdown(FLUSH_ALL);
}

static RAM: Once<Regions> = Once::new();

pub(crate) fn is_ram(start: u64, end: u64) -> bool {
    RAM.get().is_some_and(|ram| {
        ram.as_slice()
            .iter()
            .any(|r| start < r.end && r.start < end)
    })
}

// Device registers on x86 are reached with plain moves, which every
// hypervisor decodes.
macro_rules! mmio_access {
    ($read:ident, $write:ident, $ty:ty) => {
        pub(crate) unsafe fn $read(ptr: *const $ty) -> $ty {
            // SAFETY: the caller passes a mapped device register.
            unsafe { ptr.read_volatile() }
        }
        pub(crate) unsafe fn $write(ptr: *mut $ty, value: $ty) {
            // SAFETY: the caller passes a mapped device register.
            unsafe { ptr.write_volatile(value) }
        }
    };
}
mmio_access!(mmio_read8, mmio_write8, u8);
mmio_access!(mmio_read16, mmio_write16, u16);
mmio_access!(mmio_read32, mmio_write32, u32);
mmio_access!(mmio_read64, mmio_write64, u64);

// ------------------------------------------------------------- CPU state

/// The task state segment: where the CPU finds the kernel stack on a trap
/// from user mode, and the emergency stack for faults that cannot use the
/// current one.
#[repr(C, packed(4))]
pub(crate) struct Tss {
    reserved0: u32,
    pub rsp0: u64,
    rsp1: u64,
    rsp2: u64,
    reserved1: u64,
    pub ist1: u64,
    ist_rest: [u64; 6],
    reserved2: u64,
    reserved3: u16,
    iomap: u16,
}

/// Per-CPU architecture state.
pub(crate) struct ArchCpu {
    pub apic_id: Cell<u32>,
    pub gdt: UnsafeCell<[u64; 7]>,
    pub tss: UnsafeCell<Tss>,
}

impl ArchCpu {
    pub(crate) const fn new() -> Self {
        Self {
            apic_id: Cell::new(0),
            gdt: UnsafeCell::new([0; 7]),
            tss: UnsafeCell::new(Tss {
                reserved0: 0,
                rsp0: 0,
                rsp1: 0,
                rsp2: 0,
                reserved1: 0,
                ist1: 0,
                ist_rest: [0; 6],
                reserved2: 0,
                reserved3: 0,
                iomap: 104,
            }),
        }
    }
}

pub(crate) fn percpu_ptr() -> usize {
    let v: usize;
    // SAFETY: GS points at this CPU's slot from CPU bring-up on; the slot's
    // first word is its own address.
    unsafe { asm!("mov {}, gs:0", out(reg) v, options(nostack, preserves_flags, readonly)) };
    v
}

pub(crate) fn irqs_enabled() -> bool {
    let flags: u64;
    // SAFETY: reading RFLAGS through the stack.
    unsafe { asm!("pushfq", "pop {}", out(reg) flags, options(nomem, preserves_flags)) };
    flags & 0x200 != 0
}

pub(crate) fn irq_enable() {
    // SAFETY: unmasking interrupts is what the caller asked for.
    unsafe { asm!("sti", options(nomem, nostack)) };
}

pub(crate) fn irq_disable() {
    // SAFETY: masking interrupts cannot break memory safety.
    unsafe { asm!("cli", options(nomem, nostack)) };
}

pub(crate) fn wait_for_interrupt() {
    // SAFETY: STI takes effect after the next instruction, so no interrupt
    // can slip in between it and HLT and be slept through.
    unsafe { asm!("sti", "hlt", "cli", options(nomem, nostack)) };
}

pub(crate) fn spin_wait() {
    if ONLINE_MASK.load(Ordering::Relaxed) != 0 {
        service_shootdown();
    }
    core::hint::spin_loop();
}

pub(crate) fn halt() -> ! {
    loop {
        // SAFETY: stopping this CPU with interrupts off.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}

// ---------------------------------------------------------------- console

const COM1: u16 = 0x3f8;

pub(crate) fn console_init() {
    // SAFETY: the 16550 at COM1 belongs to the kernel console.
    unsafe {
        outb(COM1 + 1, 0x00); // no interrupts
        outb(COM1 + 3, 0x80); // divisor latch
        outb(COM1, 0x01); // 115200 baud
        outb(COM1 + 1, 0x00);
        outb(COM1 + 3, 0x03); // 8 bits, no parity, one stop
        outb(COM1 + 2, 0xc7); // FIFOs on and cleared
        outb(COM1 + 4, 0x03); // DTR, RTS
    }
}

pub(crate) fn console_putc(byte: u8) {
    // SAFETY: as in `console_init`.
    unsafe {
        while inb(COM1 + 5) & 0x20 == 0 {
            core::hint::spin_loop();
        }
        outb(COM1, byte);
    }
}

// ------------------------------------------------------------------ time

static TSC_BASE: AtomicU64 = AtomicU64::new(0);
/// TSC ticks per millisecond.
pub(crate) static TSC_KHZ: AtomicU64 = AtomicU64::new(0);
/// Nanoseconds per TSC tick, 32.32 fixed point.
static NS_PER_TICK: AtomicU64 = AtomicU64::new(0);

pub(crate) fn rdtsc() -> u64 {
    // SAFETY: RDTSC is always available in long mode.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Measures the TSC against the PIT. Only for machines that do not publish
/// the frequency; the contract machine has no PIT and always does.
fn calibrate_with_pit() -> u64 {
    const PIT_HZ: u64 = 1_193_182;
    const TICKS: u64 = 11_932; // 10 ms
    // SAFETY: programming PIT channel 2 through its gate at port 0x61,
    // which exists on the machines this fallback is for.
    unsafe {
        outb(0x61, (inb(0x61) & 0xfc) | 1);
        outb(0x43, 0xb0);
        outb(0x42, TICKS as u8);
        outb(0x42, (TICKS >> 8) as u8);
        let start = rdtsc();
        while inb(0x61) & 0x20 == 0 {
            core::hint::spin_loop();
        }
        (rdtsc() - start) * PIT_HZ / TICKS / 1000
    }
}

pub(crate) fn init_time() {
    let hypervisor = cpuid(1, 0)[2] & (1 << 31) != 0;
    let mut khz = 0u64;
    if hypervisor && cpuid(0x4000_0000, 0)[0] >= 0x4000_0010 {
        khz = u64::from(cpuid(0x4000_0010, 0)[0]);
    }
    if khz == 0 && cpuid(0, 0)[0] >= 0x15 {
        let [den, num, crystal, _] = cpuid(0x15, 0);
        if den != 0 && num != 0 && crystal != 0 {
            khz = u64::from(crystal) * u64::from(num) / u64::from(den) / 1000;
        }
    }
    if khz == 0 {
        khz = calibrate_with_pit();
    }
    assert!(khz > 0, "cannot determine the TSC frequency");
    TSC_KHZ.store(khz, Ordering::Relaxed);
    NS_PER_TICK.store(
        ((1_000_000u128 << 32) / u128::from(khz)) as u64,
        Ordering::Relaxed,
    );
    TSC_BASE.store(rdtsc(), Ordering::Relaxed);
}

pub(crate) fn clock_parameters() -> (u64, u64) {
    (
        TSC_BASE.load(Ordering::Relaxed),
        NS_PER_TICK.load(Ordering::Relaxed),
    )
}

unsafe extern "C" {
    static jk_vdso_text: u8;
    static jk_vdso_clock_gettime: u8;
    static jk_vdso_gettimeofday: u8;
    static jk_vdso_time: u8;
    static jk_vdso_sigreturn: u8;
    static jk_vdso_text_end: u8;
}

pub(crate) fn vdso_code() -> crate::vdso::Code {
    let at = |label: *const u8| label as usize - &raw const jk_vdso_text as usize;
    let (gettime, gettimeofday, time, sigreturn, end) = (
        at(&raw const jk_vdso_clock_gettime),
        at(&raw const jk_vdso_gettimeofday),
        at(&raw const jk_vdso_time),
        at(&raw const jk_vdso_sigreturn),
        at(&raw const jk_vdso_text_end),
    );
    crate::vdso::Code {
        machine: 62,
        version: "LINUX_2.6",
        // SAFETY: the labels delimit the vDSO code in the kernel's
        // read-only data, which is never unmapped.
        text: unsafe { core::slice::from_raw_parts(&raw const jk_vdso_text, end) },
        symbols: [
            ("__vdso_clock_gettime", gettime, gettimeofday - gettime),
            ("__vdso_gettimeofday", gettimeofday, time - gettimeofday),
            ("__vdso_time", time, sigreturn - time),
        ],
        sigreturn,
    }
}

pub(crate) fn now_ns() -> u64 {
    let ticks = rdtsc().wrapping_sub(TSC_BASE.load(Ordering::Relaxed));
    ((u128::from(ticks) * u128::from(NS_PER_TICK.load(Ordering::Relaxed))) >> 32) as u64
}

/// The TSC value at `ns` nanoseconds since boot.
pub(crate) fn tsc_at(ns: u64) -> u64 {
    let ticks = (u128::from(ns) * u128::from(TSC_KHZ.load(Ordering::Relaxed)) / 1_000_000) as u64;
    TSC_BASE.load(Ordering::Relaxed).wrapping_add(ticks)
}

pub(crate) use apic::{msi_alloc, msi_supported, set_timer, wired};

// ----------------------------------------------------------------- power

pub(crate) fn exit(code: i32) -> ! {
    // The debug exit port of the contract (and QEMU's isa-debug-exit): the
    // VM ends with status `(code << 1) | 1`.
    // SAFETY: writing the exit port ends the VM.
    unsafe { outb(0x501, code as u8) };
    // A machine without that port, Firecracker's, ends at the keyboard
    // controller's reset: the status then reaches the host only over the
    // control channel, which `jk-kernel` closes first.
    // SAFETY: pulsing the reset line ends or restarts the VM.
    unsafe { outb(0x64, 0xfe) };
    halt()
}

pub(crate) fn stop_other_cpus() {
    if ONLINE_MASK.load(Ordering::Relaxed) != 0 {
        apic::send_ipi_others(apic::VECTOR_STOP);
    }
}

pub(crate) fn send_resched_ipi(cpu: usize) {
    apic::send_ipi(cpu::slot_peek(cpu).arch.apic_id.get(), apic::VECTOR_RESCHED);
}

pub(crate) use start::start_secondaries;

// ------------------------------------------------------ threads and users

const FP_AREA: usize = 4096 - 64;

/// User-mode register state the kernel does not use itself and so only
/// saves when it switches threads: the FS base and the extended registers.
#[repr(C, align(64))]
pub(crate) struct UserState {
    fp: [u8; FP_AREA],
    pub tls: usize,
}

impl UserState {
    pub(crate) fn new() -> Self {
        let mut s = Self {
            fp: [0; FP_AREA],
            tls: 0,
        };
        // The reset state: x87 control word and MXCSR with all exceptions
        // masked. XRSTOR loads MXCSR from here whatever the header says.
        s.fp[0..2].copy_from_slice(&0x037fu16.to_le_bytes());
        s.fp[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
        s
    }
}

const MSR_FS_BASE: u32 = 0xc000_0100;

unsafe extern "C" {
    fn jk_switch_stacks(prev_sp: *mut usize, next_sp: usize);
    fn jk_thread_start();
    fn jk_enter_user(frame: *const TrapFrame, stack_top: usize) -> !;
    fn jk_copy_user(dst: *mut u8, src: *const u8, len: usize) -> usize;
    fn jk_user_load32(addr: *const u32, out: *mut u32) -> usize;
    fn jk_user_cas32(addr: *mut u32, expected: *mut u32, new: u32) -> usize;
}

pub(crate) unsafe fn switch_stacks(prev_sp: *mut usize, next_sp: usize) {
    // SAFETY: the caller (`thread::switch`) owns both contexts.
    unsafe { jk_switch_stacks(prev_sp, next_sp) }
}

/// Builds the frame `jk_switch_stacks` pops the first time a context runs.
pub(crate) unsafe fn init_stack(top: usize, entry: usize, arg: usize) -> usize {
    let sp = (top - 7 * 8) as *mut usize;
    // SAFETY: the caller owns the stack; seven words below its top are in it.
    unsafe {
        core::ptr::write_bytes(sp, 0, 7);
        sp.add(2).write(arg); // r13
        sp.add(3).write(entry); // r12
        sp.add(6).write(jk_thread_start as *const () as usize);
    }
    sp as usize
}

pub(crate) unsafe fn save_user_state(state: &mut UserState) {
    let f = features();
    // SAFETY: the area is 64-byte aligned and larger than any state the
    // enabled XCR0 bits produce (checked at CPU bring-up).
    unsafe {
        if f.fsgsbase {
            asm!("rdfsbase {}", out(reg) state.tls, options(nomem, nostack, preserves_flags));
        } else {
            state.tls = rdmsr(MSR_FS_BASE) as usize;
        }
        fp_save_raw(state);
    }
}

/// Saves the extended registers into `state`.
unsafe fn fp_save_raw(state: &mut UserState) {
    // SAFETY: the area is 64-byte aligned and larger than any state the
    // enabled XCR0 bits produce (checked at CPU bring-up).
    unsafe {
        if features().xsave {
            asm!("xsave64 [{}]", in(reg) state.fp.as_mut_ptr(), in("eax") u32::MAX, in("edx") u32::MAX, options(nostack, preserves_flags));
        } else {
            asm!("fxsave64 [{}]", in(reg) state.fp.as_mut_ptr(), options(nostack, preserves_flags));
        }
    }
}

/// Loads the extended registers from `state`, which must hold a state
/// written by `fp_save_raw`, `UserState::new` or `fp_read`.
unsafe fn fp_load_raw(state: &UserState) {
    // SAFETY: the caller's contract makes the area one the processor accepts.
    unsafe {
        if features().xsave {
            asm!("xrstor64 [{}]", in(reg) state.fp.as_ptr(), in("eax") u32::MAX, in("edx") u32::MAX, options(nostack, preserves_flags, readonly));
        } else {
            asm!("fxrstor64 [{}]", in(reg) state.fp.as_ptr(), options(nostack, preserves_flags, readonly));
        }
    }
}

/// Bytes of the extended state: the XSAVE area for the enabled features,
/// or the 512 bytes of FXSAVE.
pub(crate) fn fp_image_len() -> usize {
    static LEN: Once<usize> = Once::new();
    *LEN.call_once(|| {
        if features().xsave {
            (cpuid(0xd, 0)[1] as usize).clamp(576, FP_AREA)
        } else {
            512
        }
    })
}

pub(crate) fn fp_capture(state: &mut UserState) {
    // SAFETY: saves this thread's own registers into a state it owns.
    unsafe { fp_save_raw(state) }
}

pub(crate) fn fp_install(state: &UserState) {
    // SAFETY: the kernel has no SSE or x87 code, so the registers only
    // matter to the running user thread; `state` is valid by construction.
    unsafe { fp_load_raw(state) }
}

pub(crate) fn fp_write(state: &UserState, out: &mut [u8]) {
    let n = fp_image_len();
    out[..n].copy_from_slice(&state.fp[..n]);
}

/// Takes a state from bytes the application controls and makes it one
/// XRSTOR accepts: no reserved MXCSR bits, no features that are not
/// enabled, the standard (not compacted) format.
pub(crate) fn fp_read(state: &mut UserState, bytes: &[u8]) {
    let n = fp_image_len();
    state.fp[..n].copy_from_slice(&bytes[..n]);
    // MXCSR_MASK as the processor reports it in a saved area; 0 means the
    // default mask.
    let mut probe = UserState::new();
    fp_capture(&mut probe);
    let mut mask = u32::from_le_bytes(probe.fp[28..32].try_into().expect("four bytes"));
    if mask == 0 {
        mask = 0xffbf;
    }
    let mxcsr = u32::from_le_bytes(state.fp[24..28].try_into().expect("four bytes")) & mask;
    state.fp[24..28].copy_from_slice(&mxcsr.to_le_bytes());
    if features().xsave {
        let bv = u64::from_le_bytes(state.fp[512..520].try_into().expect("eight bytes"))
            & features().xcr0;
        state.fp[512..520].copy_from_slice(&bv.to_le_bytes());
        state.fp[520..576].fill(0);
    }
}

pub(crate) unsafe fn load_user_state(state: &UserState) {
    let f = features();
    // SAFETY: the kernel is built without SSE or x87 code, so these
    // registers only matter to the user thread being switched in; the area
    // was written by `save_user_state` or `UserState::new`.
    unsafe {
        if f.fsgsbase {
            asm!("wrfsbase {}", in(reg) state.tls, options(nomem, nostack, preserves_flags));
        } else {
            wrmsr(MSR_FS_BASE, state.tls as u64);
        }
        fp_load_raw(state);
    }
}

pub(crate) fn set_kernel_stack(top: usize) {
    let this = cpu::this();
    this.kernel_sp.set(top);
    // SAFETY: the TSS belongs to this CPU, which is the only one to write it.
    unsafe { (*this.arch.tss.get()).rsp0 = top as u64 };
}

pub(crate) fn user_tls() -> usize {
    // SAFETY: reads the FS base of the running thread.
    unsafe {
        if features().fsgsbase {
            let value: usize;
            asm!("rdfsbase {}", out(reg) value, options(nomem, nostack, preserves_flags));
            value
        } else {
            rdmsr(MSR_FS_BASE) as usize
        }
    }
}

pub(crate) fn set_user_tls(value: usize) {
    // SAFETY: the FS base belongs to the running user thread; the kernel
    // itself never uses FS.
    unsafe {
        if features().fsgsbase {
            asm!("wrfsbase {}", in(reg) value, options(nomem, nostack, preserves_flags));
        } else {
            wrmsr(MSR_FS_BASE, value as u64);
        }
    }
}

pub(crate) unsafe fn enter_user(frame: *const TrapFrame, stack_top: usize) -> ! {
    // SAFETY: the caller passes a valid frame and the top of the running
    // thread's kernel stack, and never uses that stack's contents again.
    unsafe { jk_enter_user(frame, stack_top) }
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
    unsafe { asm!("mov {}, rbp", out(reg) fp, options(nomem, nostack, preserves_flags)) };
    for _ in 0..64 {
        // Frame records are only followed inside kernel memory and upwards.
        if fp < KSTACK_BASE || !fp.is_multiple_of(8) {
            break;
        }
        // SAFETY: `fp` is an aligned kernel address holding {previous rbp,
        // return address} as long as the code was built with frame
        // pointers; a bad chain can only yield wrong addresses or stop.
        let (next, ret) = unsafe { (*(fp as *const usize), *((fp + 8) as *const usize)) };
        if ret < KERNEL_BASE {
            break;
        }
        f(ret);
        if next <= fp {
            break;
        }
        fp = next;
    }
}
