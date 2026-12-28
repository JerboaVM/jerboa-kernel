//! WebAssembly: the kernel as a wasm64 module. Experimental.
//!
//! The kernel is compiled code, not emulated. The application is an
//! unmodified ARM64 Linux program that runs on an emulated processor
//! (kwemu, from the unkernel project) linked into the module. There is no
//! emulated machine around it:
//!
//! - **User mode** is a call: [`enter_user`] runs the emulator until the
//!   program makes a system call, faults or uses up its time, handles
//!   that, and runs it again.
//! - **The MMU** is the emulator, which walks the page tables the kernel
//!   writes (in RISC-V's Sv48 layout, which is what it reads). The kernel
//!   itself has one address space, the module's linear memory, and a
//!   physical address is an address in it.
//! - **A kernel thread** is a stack of the engine. The host switches
//!   between them (JavaScript promise integration): [`switch_stacks`]
//!   suspends the caller until something switches back to it.
//! - **Interrupts** do not exist. The timer is looked at where one could
//!   arrive: when the program's time slice ends, when interrupts are
//!   enabled, and when the CPU idles.
//!
//! A program that is WebAssembly itself needs none of the first two: see
//! [`program`].
//!
//! One CPU. The devices are the contract's (virtio over PCI), and the host
//! is each of them: a register access is a call to it.

use core::cell::UnsafeCell;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::addr::{PAGE_SIZE, PhysAddr};
use crate::boot::{self, BootInfo, Regions, Seed};
use crate::paging::{self, Prot};
use crate::sync::Once;
use crate::upcall::{self, Fault};
use crate::{cpu, thread};

pub mod program;

// ------------------------------------------------------------------- host

/// What the host (JavaScript) provides.
mod host {
    #[link(wasm_import_module = "jk")]
    unsafe extern "C" {
        pub safe fn jk_host_putc(byte: u32);
        /// Milliseconds since the host started the kernel.
        pub safe fn jk_host_now() -> f64;
        /// Milliseconds since the Unix epoch.
        pub safe fn jk_host_wall() -> f64;
        pub safe fn jk_host_random() -> u64;
        pub safe fn jk_host_exit(code: i32) -> !;
        /// Suspends the calling stack for at most `ms` milliseconds.
        pub safe fn jk_host_wait(ms: f64);
        /// A stack that will call `jk_hal_thread_entry(entry, arg)` with
        /// its linear-memory stack ending at `top`. Returns its number.
        pub safe fn jk_host_ctx_new(top: usize, entry: usize, arg: usize) -> usize;
        /// A number for the stack that is running.
        pub safe fn jk_host_ctx_adopt() -> usize;
        pub safe fn jk_host_ctx_free(id: usize);
        /// Suspends stack `prev`, which is the caller, and runs `next`.
        /// Returns when something switches back to `prev`.
        pub safe fn jk_host_ctx_switch(prev: usize, next: usize);
        /// Reads a device register of `size` bytes (1, 2, 4 or 8).
        pub safe fn jk_host_mmio_read(addr: u64, size: u32) -> u64;
        pub safe fn jk_host_mmio_write(addr: u64, size: u32, value: u64);
        /// The device interrupts raised since the last call, one bit each.
        pub safe fn jk_host_irqs() -> u64;
        /// The program serves a port (`udp`: 1 for UDP, 0 for TCP).
        pub safe fn jk_host_serving(udp: u32, port: u32);
        /// A WebAssembly program of `len` bytes follows.
        pub safe fn jk_host_program_begin(len: usize);
        pub safe fn jk_host_program_push(at: usize, len: usize);
        /// Compiles and links it, suspending the calling stack. Returns
        /// the first of its table slots (see `program`), or 0.
        pub safe fn jk_host_program_load() -> usize;
    }
}

// --------------------------------------------------------------- emulator

/// `struct kw_regs` of kwemu: the registers of the emulated processor.
#[repr(C, align(16))]
struct KwRegs {
    x: [u64; 31],
    sp: u64,
    pc: u64,
    /// N, Z, C and V in bits 31 to 28.
    nzcv: u32,
    fpcr: u32,
    fpsr: u32,
    _pad: u32,
    tpidr_el0: u64,
    v: [u128; 32],
}

const _: () = assert!(core::mem::offset_of!(KwRegs, v) == 288);

#[repr(C)]
struct KwEvent {
    kind: u32,
    access: u32,
    addr: u64,
    insn: u64,
}

/// The public head of `struct kw_cpu`; the rest of the block is the
/// emulator's (TLBs, decoded code).
#[repr(C)]
struct KwCpu {
    phys_base: u64,
    pgd: u64,
    irq_pending: *const u32,
    budget: u64,
    icount: u64,
    ev: KwEvent,
    jit_busy: u32,
    flush_all: u32,
    cache_size: u64,
    cache_hold: u32,
    cache_ask: u32,
}

const KW_ABI_VERSION: u32 = 9;
/// `KW_CPU_SIZE_MAX`: what is beyond the smallest size is room for the
/// caches of decoded and compiled code, taken when a program needs it.
const KW_CPU_SIZE: usize = 24 * 1024 * 1024;

const KW_EV_BUDGET: u32 = 0;
const KW_EV_SYSCALL: u32 = 1;
const KW_EV_FAULT: u32 = 2;
const KW_EV_BREAKPOINT: u32 = 4;
const KW_EV_MISALIGNED: u32 = 5;
const KW_EV_INTERRUPT: u32 = 6;

const KW_ACCESS_WRITE: u32 = 1;
const KW_ACCESS_EXEC: u32 = 2;

unsafe extern "C" {
    fn kw_cpu_init(cpu: *mut KwCpu, size: u64);
    fn kw_run(cpu: *mut KwCpu, regs: *mut KwRegs) -> u32;
    fn kw_set_pgd(cpu: *mut KwCpu, pgd: u64);
    fn kw_flush_tlb_all(cpu: *mut KwCpu);
    fn kw_flush_tlb_range(cpu: *mut KwCpu, start: u64, end: u64);
    fn kw_clear_reservation(cpu: *mut KwCpu);
    fn kw_abi_version() -> u32;
    fn kw_isa_supported() -> u64;
}

#[repr(C, align(16))]
struct CpuBlock(UnsafeCell<[u8; KW_CPU_SIZE]>);
// SAFETY: there is one CPU and one thread of execution.
unsafe impl Sync for CpuBlock {}
static CPU_BLOCK: CpuBlock = CpuBlock(UnsafeCell::new([0; KW_CPU_SIZE]));

fn kw() -> *mut KwCpu {
    CPU_BLOCK.0.get().cast()
}

/// The registers of the emulated processor: what the hardware registers
/// are on the other architectures. The general ones are loaded from the
/// trap frame on the way into user mode; the thread pointer and the
/// floating-point registers stay here between switches.
struct Live(UnsafeCell<KwRegs>);
// SAFETY: one CPU, one thread of execution.
unsafe impl Sync for Live {}
static LIVE: Live = Live(UnsafeCell::new(KwRegs {
    x: [0; 31],
    sp: 0,
    pc: 0,
    nzcv: 0,
    fpcr: 0,
    fpsr: 0,
    _pad: 0,
    tpidr_el0: 0,
    v: [0; 32],
}));

fn live() -> *mut KwRegs {
    LIVE.0.get()
}

// ------------------------------------------------------------ page tables

// The Sv48 entry kwemu walks: flags below, frame number from bit 10.
const V: u64 = 1 << 0;
const R: u64 = 1 << 1;
const W: u64 = 1 << 2;
const X: u64 = 1 << 3;
const U: u64 = 1 << 4;
/// Accessed and dirty: always set, the kernel tracks neither through them
/// and the emulator faults on an entry without them.
const AD: u64 = (1 << 6) | (1 << 7);
const PPN_SHIFT: u32 = 10;
const PPN_MASK: u64 = (1 << 44) - 1;

pub(crate) const USER_ROOT_ENTRIES: usize = 512;

pub(crate) fn pte_table(pa: u64, _user: bool) -> u64 {
    ((pa >> 12) << PPN_SHIFT) | V
}

pub(crate) fn pte_leaf(pa: u64, prot: Prot, _level: usize) -> u64 {
    let mut e = ((pa >> 12) << PPN_SHIFT) | V | R | AD;
    if prot.contains(Prot::WRITE) {
        e |= W;
    }
    if prot.contains(Prot::EXEC) {
        e |= X;
    }
    if prot.contains(Prot::USER) {
        e |= U;
    }
    e
}

pub(crate) fn pte_present(e: u64) -> bool {
    e & V != 0
}

pub(crate) fn pte_is_leaf(e: u64, level: usize) -> bool {
    level == 0 || e & (R | W | X) != 0
}

pub(crate) fn pte_addr(e: u64) -> u64 {
    ((e >> PPN_SHIFT) & PPN_MASK) << 12
}

pub(crate) fn pte_prot(e: u64) -> Prot {
    let mut p = Prot::READ;
    if e & W != 0 {
        p = p | Prot::WRITE;
    }
    if e & X != 0 {
        p = p | Prot::EXEC;
    }
    if e & U != 0 {
        p = p | Prot::USER;
    }
    p
}

pub(crate) unsafe fn init_user_root(_root: &mut [u64; 512], _kernel: &[u64; 512]) {}

#[repr(C, align(4096))]
struct EmptyTable([u64; 512]);
static EMPTY_TABLE: EmptyTable = EmptyTable([0; 512]);

/// The root the emulator walks, and the copies to and from the program.
static ACTIVE_ROOT: AtomicU64 = AtomicU64::new(0);

fn set_root(root: u64) {
    if ACTIVE_ROOT.swap(root, Ordering::Relaxed) != root {
        // SAFETY: the CPU block was initialised at boot; `root` is a table.
        unsafe { kw_set_pgd(kw(), root) };
    }
}

pub(crate) fn activate_user(root: u64) {
    set_root(root);
}

pub(crate) fn activate_kernel_only() {
    set_root(&raw const EMPTY_TABLE as u64);
}

/// Nothing to do: the emulated processor walks the tables in the thread that
/// wrote them.
pub(crate) fn pte_barrier() {}

/// Nothing to do, as for `pte_barrier`.
pub(crate) fn pte_publish() {}

pub(crate) fn tlb_flush_page(va: usize) {
    // SAFETY: the CPU block was initialised at boot.
    unsafe { kw_flush_tlb_range(kw(), va as u64, (va + PAGE_SIZE) as u64) };
}

pub(crate) fn tlb_flush_all() {
    // SAFETY: the CPU block was initialised at boot.
    unsafe { kw_flush_tlb_all(kw()) };
}

/// The emulator checks decoded code against memory again after any flush
/// of a page that maps it, and a page that becomes executable is either
/// new at its address or flushed by the change.
pub(crate) fn sync_icache(_pa: u64) {}

static RAM_START: AtomicU64 = AtomicU64::new(0);
static RAM_END: AtomicU64 = AtomicU64::new(0);

pub(crate) fn is_ram(start: u64, end: u64) -> bool {
    start < RAM_END.load(Ordering::Relaxed) && end > RAM_START.load(Ordering::Relaxed)
}

// ------------------------------------------------------------- CPU state

pub(crate) struct ArchCpu;

impl ArchCpu {
    pub(crate) const fn new() -> Self {
        Self
    }
}

static PERCPU: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn percpu_ptr() -> usize {
    PERCPU.load(Ordering::Relaxed)
}

static IRQS_ON: AtomicBool = AtomicBool::new(false);
/// When the timer fires, in nanoseconds since boot.
static DEADLINE: AtomicU64 = AtomicU64::new(u64::MAX);
/// Look at the timer the next time interrupts are enabled.
static LOOK: AtomicBool = AtomicBool::new(false);
static ENABLES: AtomicU32 = AtomicU32::new(0);

pub(crate) fn irqs_enabled() -> bool {
    IRQS_ON.load(Ordering::Relaxed)
}

/// Where an interrupt that was waiting is taken. Reading the clock is a
/// call to the host, so it is read after an idle wait and otherwise once
/// in a number of calls.
pub(crate) fn irq_enable() {
    IRQS_ON.store(true, Ordering::Relaxed);
    let n = ENABLES.fetch_add(1, Ordering::Relaxed);
    if LOOK.swap(false, Ordering::Relaxed) || n & 0xff == 0 {
        take_interrupts(0);
    }
}

pub(crate) fn irq_disable() {
    IRQS_ON.store(false, Ordering::Relaxed);
}

/// Runs the handlers of the device interrupts the host has raised, and
/// the timer's if its time has come. Interrupts must be on, and are on
/// again when this returns.
fn take_interrupts(pc: usize) {
    let mut irqs = host::jk_host_irqs();
    let timer = now_ns() >= DEADLINE.load(Ordering::Relaxed);
    if irqs == 0 && !timer {
        return;
    }
    IRQS_ON.store(false, Ordering::Relaxed);
    while irqs != 0 {
        let irq = irqs.trailing_zeros();
        irqs &= irqs - 1;
        upcall::jk_irq(irq);
    }
    if timer {
        DEADLINE.store(u64::MAX, Ordering::Relaxed);
        crate::time::timer_fired();
        cpu::this().interrupted.set(pc);
        upcall::jk_timer();
    }
    IRQS_ON.store(true, Ordering::Relaxed);
}

/// Gives the host its turn until the timer is due or a device raises an
/// interrupt: the host returns early for one.
pub(crate) fn wait_for_interrupt() {
    let (now, deadline) = (now_ns(), DEADLINE.load(Ordering::Relaxed));
    if deadline > now {
        let ms = ((deadline - now) as f64 / 1e6).min(1000.0);
        host::jk_host_wait(ms);
        BREATH.store(now_ns(), Ordering::Relaxed);
    }
    LOOK.store(true, Ordering::Relaxed);
}

pub(crate) fn spin_wait() {
    core::hint::spin_loop();
}

pub(crate) fn halt() -> ! {
    host::jk_host_exit(255)
}

pub(crate) fn exit(code: i32) -> ! {
    host::jk_host_exit(code)
}

pub(crate) fn stop_other_cpus() {}

pub(crate) fn send_resched_ipi(_cpu: usize) {}

pub(crate) fn start_secondaries() {}

pub(crate) fn hardware_random() -> Option<u64> {
    Some(host::jk_host_random())
}

pub(crate) mod idregs {
    /// `AT_HWCAP` and `AT_HWCAP2`: what the emulated processor implements.
    pub(crate) fn hwcaps() -> (usize, usize) {
        // SAFETY: a pure function of the emulator's build.
        let isa = unsafe { super::kw_isa_supported() };
        // FP, ASIMD and CPUID (the emulator answers reads of the
        // identification registers itself), then kwemu's feature bit and
        // Linux's HWCAP bit.
        let mut caps = 0b11 | 1 << 11;
        for (kw, linux) in [
            (0, 3),   // AES
            (1, 4),   // PMULL
            (2, 5),   // SHA1
            (3, 6),   // SHA2
            (4, 7),   // CRC32
            (5, 8),   // ATOMICS
            (6, 21),  // SHA512
            (7, 17),  // SHA3
            (8, 13),  // JSCVT
            (9, 20),  // ASIMDDP
            (10, 15), // LRCPC
            (10, 26), // ILRCPC
            (11, 9),  // FPHP
            (11, 10), // ASIMDHP
        ] {
            if isa & (1 << kw) != 0 {
                caps |= 1 << linux;
            }
        }
        (caps, 0)
    }
}

// ---------------------------------------------------------------- console

pub(crate) fn console_putc(byte: u8) {
    host::jk_host_putc(u32::from(byte));
}

// A device register is a call to the host, which is the device. What a
// write sets off (a request served, a frame sent) the host does before it
// returns, so the interrupt that follows is looked for at once.
macro_rules! mmio_access {
    ($read:ident, $write:ident, $ty:ty) => {
        pub(crate) unsafe fn $read(ptr: *const $ty) -> $ty {
            host::jk_host_mmio_read(ptr as u64, size_of::<$ty>() as u32) as $ty
        }
        pub(crate) unsafe fn $write(ptr: *mut $ty, value: $ty) {
            host::jk_host_mmio_write(ptr as u64, size_of::<$ty>() as u32, value as u64);
            if irqs_enabled() {
                take_interrupts(0);
            } else {
                LOOK.store(true, Ordering::Relaxed);
            }
        }
    };
}
mmio_access!(mmio_read8, mmio_write8, u8);
mmio_access!(mmio_read16, mmio_write16, u16);
mmio_access!(mmio_read32, mmio_write32, u32);
mmio_access!(mmio_read64, mmio_write64, u64);

/// Interrupts are numbers the host raises: the message a device is given
/// carries the number, and the host reads it back from the device's table.
static NEXT_IRQ: AtomicU32 = AtomicU32::new(0);

pub(crate) fn msi_alloc() -> Option<crate::irq::Msi> {
    let irq = NEXT_IRQ.fetch_add(1, Ordering::Relaxed);
    (irq < 64).then_some(crate::irq::Msi {
        irq,
        address: 0xfee0_0000,
        data: irq,
    })
}

pub(crate) fn msi_supported() -> bool {
    true
}

pub(crate) fn wired(_slot: u8, _pin: u8) -> Option<u32> {
    None
}

/// Where the host's devices are, far above any memory the module can
/// have: the configuration space of the bus, the window the kernel may
/// place registers in, and the one the host places them in.
const PCI_ECAM: u64 = 1 << 40;
const PCI_WINDOW: (u64, u64) = (PCI_ECAM + 0x1000_0000, 0x0100_0000);
const PCI_HIGH: (u64, u64) = (PCI_ECAM + 0x2000_0000, 0x0100_0000);

// ------------------------------------------------------------------ time

pub(crate) fn now_ns() -> u64 {
    (host::jk_host_now() * 1e6) as u64
}

pub(crate) fn set_timer(deadline_ns: Option<u64>) {
    DEADLINE.store(deadline_ns.unwrap_or(u64::MAX), Ordering::Relaxed);
}

/// The vDSO's code does not read a counter here: it asks the kernel.
pub(crate) fn clock_parameters() -> (u64, u64) {
    (0, 1 << 32)
}

/// `mov x8, #nr; svc #0; ret` for the two clock calls, and
/// `mov x8, #139; svc #0` for the return from a signal handler.
static VDSO_TEXT: [u8; 32] = {
    let words: [u32; 8] = [
        0xd280_0e28, // mov x8, #113 (clock_gettime)
        0xd400_0001, // svc #0
        0xd65f_03c0, // ret
        0xd280_1528, // mov x8, #169 (gettimeofday)
        0xd400_0001,
        0xd65f_03c0,
        0xd280_1168, // mov x8, #139 (rt_sigreturn)
        0xd400_0001,
    ];
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 8 {
        let b = words[i].to_le_bytes();
        out[i * 4] = b[0];
        out[i * 4 + 1] = b[1];
        out[i * 4 + 2] = b[2];
        out[i * 4 + 3] = b[3];
        i += 1;
    }
    out
};

pub(crate) fn vdso_code() -> crate::vdso::Code {
    crate::vdso::Code {
        machine: 183,
        version: "LINUX_2.6.39",
        text: &VDSO_TEXT,
        symbols: [
            ("__kernel_clock_gettime", 0, 12),
            ("__kernel_gettimeofday", 12, 12),
            ("__kernel_rt_sigreturn", 24, 8),
        ],
        sigreturn: 24,
    }
}

// ------------------------------------------------------------ trap frame

/// The general registers of the program while it is in the kernel. The
/// layout and the methods are those of the ARM64 frame: the program is an
/// ARM64 one.
#[repr(C)]
#[derive(Clone)]
pub struct TrapFrame {
    x: [u64; 31],
    sp: u64,
    pc: u64,
    pstate: u64,
}

/// The bits of PSTATE user mode owns: the condition flags N, Z, C and V.
const PSTATE_USER: u64 = 0xf000_0000;

impl TrapFrame {
    pub fn new_user(entry: usize, sp: usize) -> Self {
        Self {
            x: [0; 31],
            sp: sp as u64,
            pc: entry as u64,
            pstate: 0,
        }
    }

    pub fn syscall_number(&self) -> usize {
        self.x[8] as usize
    }

    pub fn syscall_args(&self) -> [usize; 6] {
        core::array::from_fn(|i| self.x[i] as usize)
    }

    pub fn set_return(&mut self, value: usize) {
        self.x[0] = value as u64;
    }

    pub fn pc(&self) -> usize {
        self.pc as usize
    }

    pub fn set_pc(&mut self, pc: usize) {
        self.pc = pc as u64;
    }

    pub fn sp(&self) -> usize {
        self.sp as usize
    }

    pub fn set_sp(&mut self, sp: usize) {
        self.sp = sp as u64;
    }

    pub fn set_arg(&mut self, index: usize, value: usize) {
        self.x[index] = value as u64;
    }

    pub fn set_link(&mut self, value: usize) {
        self.x[30] = value as u64;
    }

    pub fn set_frame_pointer(&mut self, value: usize) {
        self.x[29] = value as u64;
    }

    pub fn export(&self) -> [u64; Self::REGS] {
        let mut out = [0; Self::REGS];
        out[..31].copy_from_slice(&self.x);
        out[31] = self.sp;
        out[32] = self.pc;
        out[33] = self.pstate;
        out
    }

    pub fn import(&mut self, regs: &[u64; Self::REGS]) {
        self.x.copy_from_slice(&regs[..31]);
        self.sp = regs[31];
        self.pc = regs[32];
        self.pstate = regs[33] & PSTATE_USER;
    }

    pub const REGS: usize = 34;

    pub fn restart_syscall(&mut self, _nr: usize, arg0: usize) {
        self.x[0] = arg0 as u64;
        self.pc -= 4;
    }
}

impl fmt::Display for TrapFrame {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        writeln!(
            f,
            "  pc  {:016x}  sp  {:016x}  pstate {:08x}",
            self.pc, self.sp, self.pstate
        )?;
        for (i, pair) in self.x.chunks(4).enumerate() {
            write!(f, " ")?;
            for (j, v) in pair.iter().enumerate() {
                write!(f, " x{:<2} {:016x}", i * 4 + j, v)?;
            }
            writeln!(f)?;
        }
        Ok(())
    }
}

// ------------------------------------------------------ threads and users

/// What a thread keeps of the emulated processor besides its trap frame.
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

/// The host numbers stacks from 1: a context whose saved "stack pointer"
/// is 0 is the boot stack before its first switch.
pub(crate) unsafe fn switch_stacks(prev_sp: *mut usize, next_sp: usize) {
    // SAFETY: the caller (`thread::switch`) owns both contexts.
    unsafe {
        if *prev_sp == 0 {
            *prev_sp = host::jk_host_ctx_adopt();
        }
        host::jk_host_ctx_switch(*prev_sp, next_sp);
    }
}

pub(crate) unsafe fn init_stack(top: usize, entry: usize, arg: usize) -> usize {
    host::jk_host_ctx_new(top, entry, arg)
}

/// Lets the host forget a stack that will never run again.
pub(crate) fn drop_context(id: usize) {
    if id != 0 {
        host::jk_host_ctx_free(id);
    }
}

pub(crate) unsafe fn save_user_state(state: &mut UserState) {
    // SAFETY: one thread of execution; the live registers are the running
    // thread's.
    let live = unsafe { &*live() };
    state.tls = live.tpidr_el0 as usize;
    state.fpcr = live.fpcr;
    state.fpsr = live.fpsr;
    state.v = live.v;
}

pub(crate) unsafe fn load_user_state(state: &UserState) {
    // SAFETY: as in `save_user_state`.
    let live = unsafe { &mut *live() };
    live.tpidr_el0 = state.tls as u64;
    live.fpcr = state.fpcr;
    live.fpsr = state.fpsr;
    live.v = state.v;
}

pub(crate) const FP_IMAGE: usize = 8 + 32 * 16;

pub(crate) fn fp_image_len() -> usize {
    FP_IMAGE
}

pub(crate) fn fp_capture(state: &mut UserState) {
    // SAFETY: reads the running thread's registers.
    unsafe { save_user_state(state) };
}

pub(crate) fn fp_install(state: &UserState) {
    // SAFETY: the live registers are the running thread's. The thread
    // pointer is not part of the floating-point state.
    let live = unsafe { &mut *live() };
    live.fpcr = state.fpcr;
    live.fpsr = state.fpsr;
    live.v = state.v;
}

pub(crate) fn fp_write(state: &UserState, out: &mut [u8]) {
    out[0..4].copy_from_slice(&state.fpsr.to_le_bytes());
    out[4..8].copy_from_slice(&state.fpcr.to_le_bytes());
    for (i, v) in state.v.iter().enumerate() {
        out[8 + i * 16..24 + i * 16].copy_from_slice(&v.to_le_bytes());
    }
}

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
    cpu::this().kernel_sp.set(top);
}

pub(crate) fn user_tls() -> usize {
    // SAFETY: one thread of execution.
    unsafe { (*live()).tpidr_el0 as usize }
}

pub(crate) fn set_user_tls(value: usize) {
    // SAFETY: one thread of execution.
    unsafe { (*live()).tpidr_el0 = value as u64 };
}

/// Instructions the program runs before the kernel looks at the timer.
const SLICE: u64 = 200_000;

/// User mode: runs the program on the emulator, and the kernel on what
/// stops it, for the life of the thread.
pub(crate) unsafe fn enter_user(frame: *const TrapFrame, _stack_top: usize) -> ! {
    // SAFETY: the caller passes a valid frame.
    let mut frame = unsafe { (*frame).clone() };
    let mut events = 0u32;
    loop {
        cpu::irq_disable();
        thread::before_user_return(&mut frame);
        // SAFETY: one thread of execution; nothing else holds the live
        // registers or the CPU block across this block, which calls
        // nothing of the kernel.
        let event = unsafe {
            let (regs, kw) = (&mut *live(), kw());
            regs.x = frame.x;
            regs.sp = frame.sp;
            regs.pc = frame.pc;
            regs.nzcv = frame.pstate as u32;
            (*kw).budget = SLICE;
            kw_clear_reservation(kw);
            IRQS_ON.store(true, Ordering::Relaxed);
            let kind = kw_run(kw, regs);
            frame.x = regs.x;
            frame.sp = regs.sp;
            frame.pc = regs.pc;
            frame.pstate = u64::from(regs.nzcv);
            (kind, (*kw).ev.access, (*kw).ev.addr as usize)
        };
        match event {
            (KW_EV_SYSCALL, ..) => upcall::jk_syscall(&mut frame),
            (KW_EV_BUDGET | KW_EV_INTERRUPT, ..) => {
                take_interrupts(frame.pc());
                breathe();
                continue;
            }
            (KW_EV_FAULT, access, addr) => upcall::jk_user_fault(
                &mut frame,
                Fault::Page {
                    addr,
                    write: access == KW_ACCESS_WRITE,
                    exec: access == KW_ACCESS_EXEC,
                },
            ),
            (KW_EV_BREAKPOINT, ..) => upcall::jk_user_fault(&mut frame, Fault::Breakpoint),
            (KW_EV_MISALIGNED, ..) => upcall::jk_user_fault(&mut frame, Fault::Alignment),
            // KW_EV_ILLEGAL, and nothing else there is.
            _ => upcall::jk_user_fault(&mut frame, Fault::IllegalInstruction),
        }
        // Neither does one that spins on system calls use up its budget:
        // Go's collector yields until another thread stops, which may wait
        // for a disk the host has to read. The clock is a call to the
        // host, so it is read once in a number of events.
        events = events.wrapping_add(1);
        if events.is_multiple_of(64) {
            breathe();
        }
    }
}

/// When the host last had its turn, in nanoseconds since boot.
static BREATH: AtomicU64 = AtomicU64::new(0);

/// A program that only computes never leaves this module's code, and the
/// host (a browser's page, its timers and its input) runs only when the
/// module returns to it: give it a turn now and then. The thread holds
/// nothing of the kernel here.
fn breathe() {
    const EVERY_NS: u64 = 4_000_000;
    let now = now_ns();
    if now - BREATH.load(Ordering::Relaxed) >= EVERY_NS {
        host::jk_host_wait(0.0);
        BREATH.store(now_ns(), Ordering::Relaxed);
        // What the host did meanwhile may have raised an interrupt.
        LOOK.store(true, Ordering::Relaxed);
    }
}

// ------------------------------------------------------------ user memory

/// The frame the program's page at `va` is in, if the page table allows
/// the access.
fn translate(va: usize, write: bool) -> Option<(u64, u64)> {
    let mut at = ACTIVE_ROOT.load(Ordering::Relaxed);
    for level in (0..4).rev() {
        let index = (va >> (12 + 9 * level)) & 511;
        // SAFETY: `at` is the active root or a table under it; tables are
        // frames, and this only reads one word.
        let e = unsafe { (at as *const u64).add(index).read() };
        if e & V == 0 {
            return None;
        }
        if level == 0 {
            let need = U | R | if write { W } else { 0 };
            return (e & need == need).then(|| (pte_addr(e), e));
        }
        if e & (R | W | X) != 0 {
            return None;
        }
        at = pte_addr(e);
    }
    None
}

/// As [`translate`], asking the kernel for the page when it is not there:
/// what a fault inside the copy does on the other architectures.
fn user_frame(va: usize, write: bool) -> Option<u64> {
    for _ in 0..4 {
        if let Some((pa, e)) = translate(va, write) {
            if write && e & X != 0 {
                // The emulator may hold this page decoded.
                tlb_flush_page(va & !(PAGE_SIZE - 1));
            }
            return Some(pa);
        }
        if !upcall::jk_kernel_page_fault(va, write) {
            return None;
        }
    }
    None
}

unsafe fn copy_pages(mut kernel: *mut u8, mut user: usize, mut len: usize, to_user: bool) -> usize {
    while len > 0 {
        let off = user & (PAGE_SIZE - 1);
        let n = len.min(PAGE_SIZE - off);
        let Some(pa) = user_frame(user, to_user) else {
            return 1;
        };
        let page = PhysAddr(pa).as_ptr::<u8>();
        // SAFETY: `page + off .. + n` is inside one frame the program
        // maps; `kernel` is valid for `n` bytes by the caller's contract.
        // The two may be the same frame (a file page mapped in the
        // program), hence `copy`.
        unsafe {
            if to_user {
                core::ptr::copy(kernel.cast_const(), page.add(off), n);
            } else {
                core::ptr::copy(page.add(off).cast_const(), kernel, n);
            }
            kernel = kernel.add(n);
        }
        user += n;
        len -= n;
    }
    0
}

pub(crate) unsafe fn from_user(dst: *mut u8, src: usize, len: usize) -> usize {
    if program::owns(src, len) {
        // SAFETY: the caller's contract.
        return unsafe { program::copy_in(dst, src, len) };
    }
    // SAFETY: the caller's contract.
    unsafe { copy_pages(dst, src, len, false) }
}

pub(crate) unsafe fn to_user(dst: usize, src: *const u8, len: usize) -> usize {
    if program::owns(dst, len) {
        // SAFETY: the caller's contract.
        return unsafe { program::copy_out(dst, src, len) };
    }
    // SAFETY: the caller's contract; the source is only read.
    unsafe { copy_pages(src.cast_mut(), dst, len, true) }
}

pub(crate) unsafe fn user_load32(addr: *const u32, out: &mut u32) -> usize {
    let va = addr as usize;
    if program::owns(va, 4) {
        return program::load32(va, out);
    }
    let Some(pa) = user_frame(va, false) else {
        return 1;
    };
    // SAFETY: an aligned word inside a frame the program maps.
    *out = unsafe {
        PhysAddr(pa)
            .as_ptr::<u8>()
            .add(va & (PAGE_SIZE - 1))
            .cast::<u32>()
            .read_volatile()
    };
    0
}

/// One CPU and no interrupts: the compare and the store are atomic.
pub(crate) unsafe fn user_cas32(addr: *mut u32, expected: &mut u32, new: u32) -> usize {
    let va = addr as usize;
    if program::owns(va, 4) {
        return program::cas32(va, expected, new);
    }
    let Some(pa) = user_frame(va, true) else {
        return 1;
    };
    // SAFETY: as in `user_load32`, and the page is writable.
    unsafe {
        let word = PhysAddr(pa)
            .as_ptr::<u8>()
            .add(va & (PAGE_SIZE - 1))
            .cast::<u32>();
        let seen = word.read_volatile();
        if seen == *expected {
            word.write_volatile(new);
        }
        *expected = seen;
    }
    0
}

/// The engine keeps return addresses to itself.
pub fn backtrace(_f: impl FnMut(usize)) {}

// ------------------------------------------------------------------- boot

static BOOT_INFO: Once<BootInfo> = Once::new();

/// The host calls this once, on the first stack: `ram_start..ram_end` is
/// the linear memory the kernel may hand out, with the program (`payload`)
/// and the command line placed inside it.
#[unsafe(no_mangle)]
extern "C" fn jk_wasm_boot(
    ram_start: usize,
    ram_end: usize,
    payload: usize,
    payload_len: usize,
    cmdline: usize,
    cmdline_len: usize,
) {
    PERCPU.store(
        cpu::slot(0) as *const cpu::PerCpu as usize,
        Ordering::Relaxed,
    );
    // SAFETY: the block is static, large enough and used by nothing yet.
    unsafe {
        assert!(kw_abi_version() == KW_ABI_VERSION, "kwemu of another ABI");
        kw_cpu_init(kw(), KW_CPU_SIZE as u64);
        (*kw()).phys_base = 0;
        (*kw()).irq_pending = core::ptr::null();
    }
    activate_kernel_only();
    RAM_START.store(ram_start as u64, Ordering::Relaxed);
    RAM_END.store(ram_end as u64, Ordering::Relaxed);

    let mut ram = Regions::new();
    ram.add(ram_start as u64, ram_end as u64);
    let mut free = ram;
    if payload_len > 0 {
        free.remove(payload as u64, (payload + payload_len) as u64);
    }
    if cmdline_len > 0 {
        free.remove(cmdline as u64, (cmdline + cmdline_len) as u64);
    }
    boot::set_free(free);
    paging::init_kernel_root();
    cpu::mark_online();

    // SAFETY: the host wrote the command line there and took it out of
    // the free memory above; it is never written again.
    let cmdline = unsafe { core::slice::from_raw_parts(cmdline as *const u8, cmdline_len) };
    let cmdline = core::str::from_utf8(cmdline).unwrap_or("");
    let mut seed = [0u8; boot::MAX_SEED];
    for chunk in seed.chunks_mut(8) {
        chunk.copy_from_slice(&host::jk_host_random().to_le_bytes());
    }
    upcall::jk_main(BOOT_INFO.call_once(|| BootInfo {
        ram,
        cmdline,
        payload: (payload_len > 0).then_some((PhysAddr(payload as u64), payload_len)),
        cpus: 1,
        seed: Seed::from_bytes(&seed),
        wall_clock: Some((host::jk_host_wall() / 1000.0) as u64),
        pci: Some(boot::PciHost {
            ecam: PhysAddr(PCI_ECAM),
            buses: 1,
            mmio: PCI_WINDOW,
            high: PCI_HIGH,
        }),
    }))
}

/// Tells the host that the program serves a port.
pub fn serving(udp: bool, port: u16) {
    host::jk_host_serving(u32::from(udp), u32::from(port));
}
