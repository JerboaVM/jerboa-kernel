//! Per-CPU state and interrupt masking.

use core::cell::{Cell, UnsafeCell};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::arch;
use crate::thread::Context;

/// Most CPUs a VM may have (the machine contract allows 1 to 8).
pub const MAX_CPUS: usize = 8;

/// What each CPU keeps for itself. The first fields are read by the trap
/// entry assembly at fixed offsets; do not reorder them.
#[repr(C)]
pub(crate) struct PerCpu {
    /// Address of this structure (offset 0).
    pub self_ptr: Cell<usize>,
    /// Top of the kernel stack of the running thread (offset 8).
    pub kernel_sp: Cell<usize>,
    /// Scratch for the user stack pointer during system call entry (offset 16).
    pub user_sp: Cell<usize>,
    /// Index of this CPU (offset 24).
    pub id: Cell<usize>,
    /// Top of the stack used once a kernel stack has overflowed (offset 32).
    pub emergency_sp: Cell<usize>,
    /// The context this CPU is switching away from, until the switch ends.
    pub switched_from: Cell<*const Context>,
    /// The context this CPU runs, once it has switched at least once.
    pub running: Cell<*const Context>,
    /// Another CPU, or an interrupt, asked this CPU to reschedule.
    pub need_resched: AtomicBool,
    /// Architecture state: descriptor tables, interrupt controller, timer.
    pub arch: arch::ArchCpu,
}

struct PerCpuSlot(UnsafeCell<PerCpu>);

// SAFETY: a CPU only uses its own slot, except for `need_resched`, which is
// atomic, and for the boot CPU filling a slot before its CPU starts.
unsafe impl Sync for PerCpuSlot {}

static CPUS: [PerCpuSlot; MAX_CPUS] = [const {
    PerCpuSlot(UnsafeCell::new(PerCpu {
        self_ptr: Cell::new(0),
        kernel_sp: Cell::new(0),
        user_sp: Cell::new(0),
        id: Cell::new(0),
        emergency_sp: Cell::new(0),
        switched_from: Cell::new(core::ptr::null()),
        running: Cell::new(core::ptr::null()),
        need_resched: AtomicBool::new(false),
        arch: arch::ArchCpu::new(),
    }))
}; MAX_CPUS];

static ONLINE: AtomicUsize = AtomicUsize::new(0);

/// The slot of CPU `id`, for the code that brings that CPU up.
pub(crate) fn slot(id: usize) -> &'static PerCpu {
    // SAFETY: the slots are static; see `PerCpuSlot` for the sharing rule.
    let cpu = unsafe { &*CPUS[id].0.get() };
    cpu.self_ptr.set(cpu as *const PerCpu as usize);
    cpu.id.set(id);
    cpu
}

/// The slot of the CPU running this code.
pub(crate) fn this() -> &'static PerCpu {
    // SAFETY: the architecture register points at this CPU's static slot
    // from `arch` CPU bring-up on, before any caller of this function runs.
    unsafe { &*(arch::percpu_ptr() as *const PerCpu) }
}

/// Records that the running CPU is up.
pub(crate) fn mark_online() {
    ONLINE.fetch_add(1, Ordering::AcqRel);
}

/// Index of the CPU running this code. Stable for as long as the caller does
/// not block: the kernel only moves a thread between CPUs when it switches.
pub fn id() -> usize {
    this().id.get()
}

/// CPUs that are running.
pub fn online() -> usize {
    ONLINE.load(Ordering::Acquire)
}

/// Whether interrupts were enabled before [`irq_save`].
#[derive(Clone, Copy)]
pub struct IrqState(bool);

/// Disables interrupts and returns what they were.
pub fn irq_save() -> IrqState {
    let was = arch::irqs_enabled();
    arch::irq_disable();
    IrqState(was)
}

/// Puts interrupts back to what [`irq_save`] found.
pub fn irq_restore(state: IrqState) {
    if state.0 {
        arch::irq_enable();
    }
}

/// Enables interrupts.
pub fn irq_enable() {
    arch::irq_enable();
}

/// Disables interrupts.
pub fn irq_disable() {
    arch::irq_disable();
}

/// Whether interrupts are enabled.
pub fn irqs_enabled() -> bool {
    arch::irqs_enabled()
}

/// Waits for an interrupt with the CPU halted, then returns with interrupts
/// off. Must be called with interrupts off: the wait and the unmasking are
/// atomic, so an interrupt that arrives just before is not slept through.
pub fn wait_for_interrupt() {
    arch::wait_for_interrupt();
}

/// Asks CPU `cpu` to reschedule as soon as it can.
pub fn request_resched(cpu: usize) {
    slot_peek(cpu).need_resched.store(true, Ordering::Release);
    if cpu != id() {
        arch::send_resched_ipi(cpu);
    }
}

/// A random number from the processor's own generator (RDSEED or RDRAND
/// on x86_64, RNDR on ARM64), or `None` when it has none or it gave
/// nothing this time.
pub fn hardware_random() -> Option<u64> {
    arch::hardware_random()
}

/// Reads and clears this CPU's reschedule request.
pub fn take_resched() -> bool {
    this().need_resched.swap(false, Ordering::AcqRel)
}

/// Whether this CPU has a reschedule request pending.
pub fn resched_pending() -> bool {
    this().need_resched.load(Ordering::Acquire)
}

/// The slot of another CPU, to read what it published.
pub(crate) fn slot_peek(id: usize) -> &'static PerCpu {
    // SAFETY: static slot; callers only touch its atomic fields, or fields
    // written once before that CPU started.
    unsafe { &*CPUS[id].0.get() }
}

/// Starts every CPU other than the boot CPU; each enters
/// [`crate::upcall::jk_secondary_main`]. Returns how many are online.
pub fn start_secondaries() -> usize {
    arch::start_secondaries();
    online()
}
