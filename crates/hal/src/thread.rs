//! Kernel stacks, the context switch and the way into user mode.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU8, Ordering};

use crate::addr::{PAGE_SIZE, PhysAddr};
use crate::{TrapFrame, arch, cpu, upcall};

/// Each stack has a 64 KiB slot: the lower half is never mapped and catches
/// overflows, the upper half is the stack. The trap entry code relies on
/// this layout to tell an overflow from any other fault.
pub(crate) const STACK_SLOT: usize = 64 * 1024;
/// Usable bytes of a kernel stack.
pub const STACK_SIZE: usize = STACK_SLOT / 2;

#[cfg(not(target_family = "wasm"))]
mod stacks {
    use alloc::vec::Vec;
    use core::sync::atomic::AtomicUsize;

    use super::*;
    use crate::addr::KSTACK_BASE;
    use crate::paging::{self, Prot};
    use crate::sync::SpinLock;

    static FREE_SLOTS: SpinLock<Vec<usize>> = SpinLock::new(Vec::new());
    static NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);

    /// A kernel stack. Stacks are recycled, mapped, when dropped: unmapping one
    /// would need every CPU to flush it, for memory the next thread wants back.
    pub(super) struct KernelStack {
        slot: usize,
    }

    impl KernelStack {
        pub(super) fn new() -> Option<Self> {
            if let Some(slot) = FREE_SLOTS.lock().pop() {
                return Some(Self { slot });
            }
            let slot = NEXT_SLOT.fetch_add(1, Ordering::Relaxed);
            let base = KSTACK_BASE + slot * STACK_SLOT + STACK_SLOT - STACK_SIZE;
            for page in 0..STACK_SIZE / PAGE_SIZE {
                let Some(PhysAddr(pa)) = upcall::jk_frame_alloc(0) else {
                    // The pages mapped so far stay mapped in a slot that is never
                    // reused: a leak of at most one stack under memory exhaustion.
                    return None;
                };
                paging::kernel_map(
                    base + page * PAGE_SIZE,
                    pa,
                    PAGE_SIZE,
                    Prot::READ | Prot::WRITE,
                    false,
                );
            }
            Some(Self { slot })
        }

        pub(super) fn top(&self) -> usize {
            KSTACK_BASE + (self.slot + 1) * STACK_SLOT
        }
    }

    impl Drop for KernelStack {
        fn drop(&mut self) {
            FREE_SLOTS.lock().push(self.slot);
        }
    }
}

/// On WebAssembly there is no kernel address space to map a stack in: a
/// stack is a run of frames, with nothing below it to catch an overflow.
/// It holds only what the compiler keeps in linear memory; return
/// addresses and most locals are on the engine's own stack.
#[cfg(target_family = "wasm")]
mod stacks {
    use super::*;

    /// 256 KiB.
    const ORDER: usize = 6;

    pub(super) struct KernelStack {
        base: PhysAddr,
    }

    impl KernelStack {
        pub(super) fn new() -> Option<Self> {
            Some(Self {
                base: upcall::jk_frame_alloc(ORDER)?,
            })
        }

        pub(super) fn top(&self) -> usize {
            self.base.0 as usize + (PAGE_SIZE << ORDER)
        }
    }

    impl Drop for KernelStack {
        fn drop(&mut self) {
            upcall::jk_frame_free(self.base, ORDER);
        }
    }
}
use stacks::KernelStack;

/// A stack for a CPU's boot path, which becomes its idle thread and never
/// ends. Returns the top of the stack.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn alloc_boot_stack() -> Option<usize> {
    let stack = KernelStack::new()?;
    let top = stack.top();
    core::mem::forget(stack);
    Some(top)
}

const SUSPENDED: u8 = 0;
const RUNNING: u8 = 1;

/// The saved state of a thread that is not running, and the stack it runs on.
pub struct Context {
    /// Stack pointer saved by the last switch away.
    sp: UnsafeCell<usize>,
    /// SUSPENDED or RUNNING: a context runs on one CPU at a time.
    state: AtomicU8,
    stack: Option<KernelStack>,
    /// User thread pointer and floating point registers, for threads that
    /// enter user mode.
    user: Option<Box<arch::UserState>>,
}

// SAFETY: `sp` and `user` are only touched by the CPU that owns the context
// according to `state`, or before the context first runs.
unsafe impl Sync for Context {}
// SAFETY: the context owns its stack and user state.
unsafe impl Send for Context {}

impl Context {
    /// A context that will call `entry(arg)` on a new stack the first time it
    /// is switched to. `user` reserves room for user-mode register state.
    pub fn new(entry: fn(usize) -> !, arg: usize, user: bool) -> Option<Self> {
        let stack = KernelStack::new()?;
        // SAFETY: the stack is mapped, unused and owned by this context.
        let sp = unsafe { arch::init_stack(stack.top(), entry as usize, arg) };
        Some(Self {
            sp: UnsafeCell::new(sp),
            state: AtomicU8::new(SUSPENDED),
            stack: Some(stack),
            user: user.then(|| Box::new(arch::UserState::new())),
        })
    }

    /// The context of the code that is running now, on the stack it already
    /// has: how a CPU's boot path becomes its idle thread.
    pub fn current() -> Self {
        Self {
            sp: UnsafeCell::new(0),
            state: AtomicU8::new(RUNNING),
            stack: None,
            user: None,
        }
    }

    /// Sets the user thread pointer the context starts with (`CLONE_SETTLS`).
    /// Only before the context first runs.
    pub fn set_tls(&mut self, value: usize) {
        if let Some(user) = &mut self.user {
            user.tls = value;
        }
    }

    /// Gives the context the floating-point registers and thread pointer
    /// the running thread has now: what a thread created by `clone`
    /// starts with. Only before the context first runs.
    pub fn inherit_user_state(&mut self) {
        if let Some(user) = &mut self.user {
            // SAFETY: reads the running thread's registers into a state
            // that no CPU uses yet.
            unsafe { arch::save_user_state(user) };
        }
    }

    fn stack_top(&self) -> usize {
        self.stack.as_ref().map_or(0, KernelStack::top)
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        assert!(
            self.state.load(Ordering::Acquire) == SUSPENDED || self.stack.is_none(),
            "dropping a context that is running"
        );
        #[cfg(target_family = "wasm")]
        if self.stack.is_some() {
            arch::drop_context(*self.sp.get_mut());
        }
    }
}

/// Switches this CPU from `prev`, which must be the running context, to
/// `next`. Returns when something switches back to `prev`, possibly on
/// another CPU. Interrupts must be off.
///
/// The contexts are taken by value and parked in the per-CPU area, not on
/// the stack: the stack of a thread that never runs again is never unwound,
/// and a reference left on it would never be released.
pub fn switch(prev: Arc<Context>, next: Arc<Context>) {
    assert!(!cpu::irqs_enabled(), "context switch with interrupts on");
    // `next` may still be on its way out of another CPU: wait for that CPU
    // to save it. Anything else found RUNNING here is a kernel bug, and
    // spinning (visibly) is safer than running one stack on two CPUs.
    while next
        .state
        .compare_exchange_weak(SUSPENDED, RUNNING, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    let this = cpu::this();
    let next = Arc::into_raw(next);
    let was_running = this.running.replace(next);
    if !was_running.is_null() {
        // SAFETY: `running` holds a reference taken with `Arc::into_raw` by
        // the switch that started that context. It is `prev`, which the
        // caller's reference keeps alive, so this only drops a count.
        drop(unsafe { Arc::from_raw(was_running) });
    }
    let prev = Arc::into_raw(prev);
    this.switched_from.set(prev);
    // SAFETY: `prev` runs on this CPU and `next` is ours by the exchange
    // above, so both user states and stack pointers are exclusively ours;
    // the references parked above keep both alive across the switch.
    unsafe {
        if let Some(user) = &(*prev).user {
            arch::save_user_state(&mut *(&raw const **user).cast_mut());
        }
        if let Some(user) = &(*next).user {
            arch::load_user_state(user);
        }
        arch::set_kernel_stack((*next).stack_top());
        arch::switch_stacks((*prev).sp.get(), *(*next).sp.get());
    }
    finish_switch();
}

/// Marks the context this CPU switched away from as saved and lets go of
/// it. Runs on the new stack, first thing after every switch.
fn finish_switch() {
    let from = cpu::this().switched_from.replace(core::ptr::null());
    if !from.is_null() {
        // SAFETY: `from` is the reference `switch` parked with
        // `Arc::into_raw`; nothing else releases it.
        unsafe {
            (*from).state.store(SUSPENDED, Ordering::Release);
            drop(Arc::from_raw(from));
        }
    }
}

/// First Rust code of a new context, called by the architecture's trampoline.
#[unsafe(no_mangle)]
extern "C" fn jk_hal_thread_entry(entry: usize, arg: usize) -> ! {
    finish_switch();
    // SAFETY: `entry` is the `fn(usize) -> !` given to `Context::new`.
    let entry: fn(usize) -> ! = unsafe { core::mem::transmute(entry) };
    entry(arg)
}

/// Leaves the kernel for user mode with the registers in `frame`. The
/// running context must have been created with `user: true`.
pub fn enter_user(frame: &TrapFrame) -> ! {
    cpu::irq_disable();
    let top = cpu::this().kernel_sp.get();
    assert!(top != 0, "enter_user on a context without a kernel stack");
    // SAFETY: `top` is the top of this thread's kernel stack, interrupts
    // are off, and this function never returns, so nothing uses what the
    // frame overwrites there.
    unsafe { arch::enter_user(frame, top) }
}

/// The floating-point and vector registers of a user thread, taken out of
/// the processor: what a signal frame carries.
pub struct FpState(Box<arch::UserState>);

impl FpState {
    /// The registers of the running thread as they are now.
    pub fn capture() -> Self {
        let mut state = Box::new(arch::UserState::new());
        arch::fp_capture(&mut state);
        Self(state)
    }

    /// Loads the state into the processor, for the running thread.
    pub fn install(&self) {
        arch::fp_install(&self.0);
    }

    /// Size of the state as bytes. Fixed for the life of the VM.
    pub fn image_len() -> usize {
        arch::fp_image_len()
    }

    /// Writes the state to `out`, [`FpState::image_len`] bytes: the
    /// XSAVE area on x86_64; `fpsr`, `fpcr` and `v0`..`v31` on ARM64.
    pub fn write_to(&self, out: &mut [u8]) {
        arch::fp_write(&self.0, out);
    }

    /// The state in `bytes`, which may come from the application: anything
    /// the processor would refuse is cleared.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < Self::image_len() {
            return None;
        }
        let mut state = Box::new(arch::UserState::new());
        arch::fp_read(&mut state, bytes);
        Some(Self(state))
    }
}

/// Sets the user thread pointer of the running thread (`arch_prctl`, `clone`).
pub fn set_current_tls(value: usize) {
    arch::set_user_tls(value);
}

/// The user thread pointer of the running thread.
pub fn current_tls() -> usize {
    arch::user_tls()
}

/// What runs before every return to user mode. Called by the trap paths
/// with interrupts off.
pub(crate) fn before_user_return(frame: &mut TrapFrame) {
    upcall::jk_user_return(frame);
}
