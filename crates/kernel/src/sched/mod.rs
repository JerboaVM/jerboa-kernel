//! Threads and the SMP scheduler.
//!
//! Each CPU has a run queue and an idle thread. A thread runs until it
//! blocks, yields, or its time slice ends while it is in user mode; kernel
//! code is not preempted. An idle CPU takes work from the others' queues.
//!
//! A thread is in exactly one state. `Blocking` is the window between a
//! thread deciding to sleep and its CPU having switched away from it: a
//! wake-up in that window turns the thread back to `Running`, and the CPU
//! that finishes the switch puts it back on a queue instead of leaving it
//! asleep. That closes the lost wake-up race without holding a lock across
//! the switch.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};

use jk_hal::cpu::{self, MAX_CPUS};
use jk_hal::sync::{Once, SpinLock};
use jk_hal::thread::{self, Context};
use jk_hal::{println, time};

use crate::mm::AddressSpace;
use crate::process::{Process, UserThread};
use crate::trace;

pub mod wait;

/// Thread identifier, unique in the VM.
pub type Tid = u32;

/// How long a thread runs before another runnable one gets the CPU.
pub const SLICE_NS: u64 = 10_000_000;

const RUNNING: u8 = 0;
const RUNNABLE: u8 = 1;
const BLOCKING: u8 = 2;
const BLOCKED: u8 = 3;
const DEAD: u8 = 4;

type Entry = Box<dyn FnOnce() + Send>;

/// A kernel or user thread.
pub struct Thread {
    pub tid: Tid,
    pub name: String,
    /// The process the thread belongs to; `None` for kernel threads.
    pub process: Option<Arc<Process>>,
    /// What a thread of a process has besides: signals, exit bookkeeping.
    pub user: UserThread,
    /// Time the thread has run, in nanoseconds, up to its last switch out.
    cpu_ns: AtomicU64,
    /// When the thread last got a CPU.
    since: AtomicU64,
    ctx: Arc<Context>,
    state: AtomicU8,
    /// CPU the thread last ran on, where it is queued again by preference.
    last_cpu: AtomicUsize,
    idle: bool,
    /// What the thread runs when it first gets a CPU.
    entry: SpinLock<Option<Entry>>,
}

impl Thread {
    /// The state as a word, for the state dump.
    pub fn state_name(&self) -> &'static str {
        match self.state.load(Ordering::Relaxed) {
            RUNNING => "running",
            RUNNABLE => "runnable",
            BLOCKING => "blocking",
            BLOCKED => "blocked",
            _ => "dead",
        }
    }

    /// Whether the thread has a reason to give up a wait and go back to
    /// user mode: a signal to handle, or the end of the thread or of its
    /// process.
    pub fn interrupted(&self) -> bool {
        self.user.wants_attention() || self.process.as_ref().is_some_and(|p| p.exiting())
    }

    /// Time the thread has spent on a CPU, in nanoseconds.
    pub fn cpu_time(&self) -> u64 {
        let ran = self.cpu_ns.load(Ordering::Relaxed);
        if self.state.load(Ordering::Relaxed) == RUNNING {
            ran + time::now_ns().saturating_sub(self.since.load(Ordering::Relaxed))
        } else {
            ran
        }
    }
}

struct Cpu {
    queue: SpinLock<VecDeque<Arc<Thread>>>,
    /// Length of `queue`, readable without the lock.
    queued: AtomicUsize,
    current: SpinLock<Option<Arc<Thread>>>,
    /// The thread this CPU switched away from, until the switch is finished.
    previous: SpinLock<Option<Arc<Thread>>>,
    idle: Once<Arc<Thread>>,
    /// The address space loaded in this CPU's page table register. Held so
    /// that it outlives its last thread for as long as a CPU still uses it.
    space: SpinLock<Option<Arc<AddressSpace>>>,
    /// When the running thread's slice ends.
    slice_end: AtomicU64,
    switches: AtomicU64,
    /// Times the CPU stopped to wait for an interrupt.
    halts: AtomicU64,
    /// Nanoseconds it spent so.
    halted_ns: AtomicU64,
}

static CPUS: [Cpu; MAX_CPUS] = [const {
    Cpu {
        queue: SpinLock::new(VecDeque::new()),
        queued: AtomicUsize::new(0),
        current: SpinLock::new(None),
        previous: SpinLock::new(None),
        idle: Once::new(),
        space: SpinLock::new(None),
        slice_end: AtomicU64::new(u64::MAX),
        switches: AtomicU64::new(0),
        halts: AtomicU64::new(0),
        halted_ns: AtomicU64::new(0),
    }
}; MAX_CPUS];

static NEXT_TID: AtomicU32 = AtomicU32::new(1);
static THREADS: SpinLock<BTreeMap<Tid, Weak<Thread>>> = SpinLock::new(BTreeMap::new());

/// Allocates a thread identifier.
pub fn new_tid() -> Tid {
    NEXT_TID.fetch_add(1, Ordering::Relaxed)
}

/// Turns the code running on this CPU into its idle thread. Called once per
/// CPU, before anything else of the scheduler.
pub fn init_cpu() {
    let cpu = cpu::id();
    let idle = Arc::new(Thread {
        tid: 0,
        name: alloc::format!("idle/{cpu}"),
        process: None,
        user: UserThread::default(),
        cpu_ns: AtomicU64::new(0),
        since: AtomicU64::new(0),
        ctx: Arc::new(Context::current()),
        state: AtomicU8::new(RUNNING),
        last_cpu: AtomicUsize::new(cpu),
        idle: true,
        entry: SpinLock::new(None),
    });
    CPUS[cpu].idle.call_once(|| idle.clone());
    *CPUS[cpu].current.lock() = Some(idle);
}

/// The thread running on this CPU.
pub fn current() -> Arc<Thread> {
    CPUS[cpu::id()]
        .current
        .lock()
        .clone()
        .expect("scheduler used before init_cpu")
}

/// The process of the running thread, if it is a user thread.
pub fn current_process() -> Option<Arc<Process>> {
    CPUS[cpu::id()]
        .current
        .lock()
        .as_ref()
        .and_then(|t| t.process.clone())
}

/// What kind of thread to create.
pub struct Spawn<'a> {
    pub name: &'a str,
    /// The process the thread belongs to and its identifier there; `None`
    /// makes a kernel thread.
    pub process: Option<(Arc<Process>, Tid)>,
    /// User thread pointer to start with (`CLONE_SETTLS`).
    pub tls: Option<usize>,
    /// Start with the floating-point state and thread pointer of the
    /// thread that creates this one, as `clone` does.
    pub inherit: bool,
}

/// Creates a thread that runs `entry` and makes it runnable. Returns `None`
/// when there is no memory for it or its process is ending.
pub fn spawn(opts: Spawn, entry: impl FnOnce() + Send + 'static) -> Option<Arc<Thread>> {
    let mut ctx = Context::new(thread_main, 0, opts.process.is_some())?;
    if opts.inherit {
        ctx.inherit_user_state();
    }
    if let Some(tls) = opts.tls {
        ctx.set_tls(tls);
    }
    let (process, tid) = match opts.process {
        Some((p, tid)) => (Some(p), tid),
        None => (None, new_tid()),
    };
    let thread = Arc::new(Thread {
        tid,
        name: opts.name.into(),
        process,
        user: UserThread::default(),
        cpu_ns: AtomicU64::new(0),
        since: AtomicU64::new(0),
        ctx: Arc::new(ctx),
        state: AtomicU8::new(RUNNABLE),
        last_cpu: AtomicUsize::new(cpu::id()),
        idle: false,
        entry: SpinLock::new(Some(Box::new(entry))),
    });
    if let Some(process) = &thread.process
        && !process.add_thread(&thread)
    {
        return None;
    }
    THREADS.lock().insert(tid, Arc::downgrade(&thread));
    enqueue(thread.clone());
    Some(thread)
}

/// Number of threads, kernel threads included.
pub fn thread_count() -> usize {
    THREADS.lock().len()
}

/// The thread with identifier `tid`, if it is alive.
pub fn find(tid: Tid) -> Option<Arc<Thread>> {
    THREADS.lock().get(&tid).and_then(Weak::upgrade)
}

/// First code of every spawned thread.
fn thread_main(_arg: usize) -> ! {
    finish_switch();
    cpu::irq_enable();
    let entry = current().entry.lock().take();
    if let Some(entry) = entry {
        entry();
    }
    exit_current()
}

/// Ends the running thread.
pub fn exit_current() -> ! {
    let me = current();
    THREADS.lock().remove(&me.tid);
    trace!(Sched, "exit tid {}", me.tid);
    cpu::irq_disable();
    me.state.store(DEAD, Ordering::Release);
    drop(me);
    schedule();
    unreachable!("a dead thread was scheduled again");
}

/// Puts a runnable thread on a run queue and tells that CPU if it is idle.
fn enqueue(thread: Arc<Thread>) {
    let online = cpu::online();
    let last = thread.last_cpu.load(Ordering::Relaxed);
    // Prefer the CPU the thread last ran on, unless it is busy and another
    // one has nothing to do.
    let load = |c: usize| CPUS[c].queued.load(Ordering::Relaxed) + usize::from(!is_idle(c));
    let here = cpu::id();
    let target = if hands_over(here) {
        // Here, and no other CPU is woken for it: a CPU that sleeps is
        // an interrupt and, in a VM, a visit to the host away.
        here
    } else if last < online && load(last) == 0 {
        last
    } else {
        (0..online).min_by_key(|&c| load(c)).unwrap_or(0)
    };
    let cpu = &CPUS[target];
    {
        // The count changes with the queue locked, so that it never
        // disagrees with the queue for a CPU that takes the lock: counted
        // after the push, a thread could be popped before it was counted
        // and the count would pass below zero.
        let mut queue = cpu.queue.lock();
        queue.push_back(thread);
        cpu.queued.store(queue.len(), Ordering::Release);
    }
    // An idle CPU must wake up for it. So must one whose thread runs
    // without a time slice because nothing else was runnable when it got
    // the CPU: no timer would ever take the CPU from it, and with every
    // CPU in that state the new thread would wait for ever.
    if is_idle(target) || cpu.slice_end.load(Ordering::Relaxed) == u64::MAX {
        cpu::request_resched(target);
    }
}

/// Whether a thread made runnable from this CPU should run on it: the CPU
/// has nothing waiting and what it runs is about to stop. That is so in
/// an interrupt that found the CPU idle, and for a kernel thread, which
/// wakes others as the last thing it does before it waits again (the
/// network thread for whom a packet is for, the thread that writes files
/// back for whom it made room). One that has more to do says so with
/// [`share`].
fn hands_over(here: usize) -> bool {
    let cpu = &CPUS[here];
    cpu.queued.load(Ordering::Relaxed) == 0
        && cpu
            .current
            .try_lock()
            .is_some_and(|c| c.as_ref().is_none_or(|t| t.idle || t.process.is_none()))
}

/// For a kernel thread that goes on working with threads waiting behind
/// it on its CPU: a CPU with nothing to do is told to come and take them.
pub fn share() {
    let here = cpu::id();
    if CPUS[here].queued.load(Ordering::Relaxed) == 0 {
        return;
    }
    let free = (0..cpu::online())
        .find(|&c| c != here && is_idle(c) && CPUS[c].queued.load(Ordering::Relaxed) == 0);
    if let Some(cpu) = free {
        cpu::request_resched(cpu);
    }
}

fn is_idle(cpu: usize) -> bool {
    // A racy read: the worst outcome is one interrupt too many or a wake-up
    // that waits for the next slice.
    CPUS[cpu]
        .current
        .try_lock()
        .is_none_or(|c| c.as_ref().is_none_or(|t| t.idle))
}

/// Takes the next thread for this CPU: its own queue first, then another's.
fn pick_next(this: usize) -> Option<Arc<Thread>> {
    let take = |c: usize| {
        if CPUS[c].queued.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut queue = CPUS[c].queue.lock();
        let t = queue.pop_front()?;
        CPUS[c].queued.store(queue.len(), Ordering::Release);
        Some(t)
    };
    take(this).or_else(|| (1..cpu::online()).find_map(|i| take((this + i) % cpu::online())))
}

/// Whether there is a thread this CPU could run instead of the current one.
pub fn work_pending() -> bool {
    (0..cpu::online()).any(|c| CPUS[c].queued.load(Ordering::Acquire) != 0)
}

/// Gives the CPU to the next runnable thread. Returns when this thread runs
/// again. Must not be called with a spinlock held.
pub fn schedule() {
    let irq = cpu::irq_save();
    cpu::take_resched();
    let this = cpu::id();
    let cpu = &CPUS[this];
    let prev = cpu
        .current
        .lock()
        .clone()
        .expect("scheduler used before init_cpu");
    let staying = prev.state.load(Ordering::Acquire) == RUNNING;
    let next = match pick_next(this) {
        Some(next) => next,
        // Nothing else to run: keep going, or idle if this thread cannot.
        None if staying => {
            arm_timer(this, false);
            cpu::irq_restore(irq);
            return;
        }
        None => cpu.idle.get().expect("CPU without an idle thread").clone(),
    };
    if Arc::ptr_eq(&prev, &next) {
        arm_timer(this, false);
        cpu::irq_restore(irq);
        return;
    }
    next.state.store(RUNNING, Ordering::Release);
    next.last_cpu.store(this, Ordering::Relaxed);
    trace!(
        Sched,
        "switch {} ({}) -> {} ({})", prev.tid, prev.name, next.tid, next.name
    );
    // Load the next thread's address space. A kernel thread keeps whatever
    // is loaded: it never touches user memory.
    if let Some(process) = &next.process {
        let mut space = cpu.space.lock();
        if !space
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, &process.space))
        {
            process.space.activate();
            *space = Some(process.space.clone());
        }
    }
    cpu.switches.fetch_add(1, Ordering::Relaxed);
    let now = arm_timer(this, !next.idle);
    prev.cpu_ns.fetch_add(
        now.saturating_sub(prev.since.load(Ordering::Relaxed)),
        Ordering::Relaxed,
    );
    next.since.store(now, Ordering::Relaxed);
    // Nothing that owns a reference may stay on this stack across the
    // switch: the stack of a dead thread is never unwound. The threads move
    // into the per-CPU slots and the contexts into the hardware layer's.
    let (prev_ctx, next_ctx) = (prev.ctx.clone(), next.ctx.clone());
    *cpu.current.lock() = Some(next);
    *cpu.previous.lock() = Some(prev);
    thread::switch(prev_ctx, next_ctx);
    finish_switch();
    cpu::irq_restore(irq);
}

/// Deals with the thread this CPU just switched away from. Runs on the new
/// thread's stack, right after every switch.
fn finish_switch() {
    let cpu = &CPUS[cpu::id()];
    let Some(prev) = cpu.previous.lock().take() else {
        return;
    };
    if prev.idle {
        return;
    }
    match prev.state.load(Ordering::Acquire) {
        DEAD => {}
        BLOCKING
            if prev
                .state
                .compare_exchange(BLOCKING, BLOCKED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok() => {}
        // Preempted, yielding, or woken before it had finished going to
        // sleep: it wants a CPU again.
        _ => {
            prev.state.store(RUNNABLE, Ordering::Release);
            enqueue(prev);
        }
    }
}

/// Marks the running thread as about to sleep. Call it while holding the
/// lock that the waker takes before calling [`wake`], then release the lock
/// and call [`schedule`].
pub fn prepare_to_block() {
    let me = current();
    me.state.store(BLOCKING, Ordering::Release);
    // The caller looks at its condition next, and a waker changes the
    // condition and then looks at this state: a store followed by a load
    // on each side. Without a full fence on both sides each may see the
    // other's old value (x86 lets a load pass an earlier store), and the
    // thread sleeps with nobody left to wake it. The other fence is in
    // `wake`.
    fence(Ordering::SeqCst);
}

/// Undoes [`prepare_to_block`] when the thread finds it need not sleep.
pub fn cancel_block() {
    let me = current();
    let _ = me
        .state
        .compare_exchange(BLOCKING, RUNNING, Ordering::AcqRel, Ordering::Acquire);
}

/// Makes a sleeping thread runnable. Returns whether it was asleep.
pub fn wake(thread: &Arc<Thread>) -> bool {
    // Pairs with the fence in `prepare_to_block`: what the caller changed
    // before this call is seen by a thread that has not gone to sleep yet,
    // or this sees that it is going to sleep.
    fence(Ordering::SeqCst);
    loop {
        match thread.state.load(Ordering::Acquire) {
            BLOCKED => {
                if thread
                    .state
                    .compare_exchange(BLOCKED, RUNNABLE, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    enqueue(thread.clone());
                    return true;
                }
            }
            BLOCKING => {
                if thread
                    .state
                    .compare_exchange(BLOCKING, RUNNING, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return true;
                }
            }
            _ => return false,
        }
    }
}

/// Makes `thread` notice something that concerns it (a signal, the end of
/// its process): wakes it if it sleeps, and interrupts it if it runs in
/// user mode on another CPU, so that it passes through the kernel.
pub fn kick(thread: &Arc<Thread>) {
    if !wake(thread) && thread.state.load(Ordering::Acquire) == RUNNING {
        cpu::request_resched(thread.last_cpu.load(Ordering::Relaxed));
    }
}

/// Lets other runnable threads use the CPU.
pub fn yield_now() {
    schedule();
}

/// Programs this CPU's timer for the nearer of the next kernel timer and,
/// when `slice` is set, the end of a new time slice.
fn arm_timer(this: usize, slice: bool) -> u64 {
    let now = time::now_ns();
    let slice_end = if slice { now + SLICE_NS } else { u64::MAX };
    CPUS[this].slice_end.store(slice_end, Ordering::Relaxed);
    let deadline = slice_end
        .min(crate::time::next_deadline())
        .min(crate::profile::deadline(this));
    time::set_timer((deadline != u64::MAX).then_some(deadline));
    now
}

/// The timer interrupt: runs expired kernel timers and ends the slice of the
/// running thread if another one is waiting.
pub fn timer_tick() {
    crate::time::run_expired();
    let this = cpu::id();
    let cpu = &CPUS[this];
    let now = time::now_ns();
    crate::profile::tick(this, now);
    let mut slice_end = cpu.slice_end.load(Ordering::Relaxed);
    if now >= slice_end {
        if work_pending() {
            cpu::request_resched(this);
        }
        slice_end = now + SLICE_NS;
        cpu.slice_end.store(slice_end, Ordering::Relaxed);
    }
    let deadline = slice_end
        .min(crate::time::next_deadline())
        .min(crate::profile::deadline(this));
    time::set_timer((deadline != u64::MAX).then_some(deadline));
}

/// Re-arms this CPU's timer after a kernel timer was added that may be due
/// before what the timer is set for.
pub fn timer_added() {
    let irq = cpu::irq_save();
    let this = cpu::id();
    let deadline = CPUS[this]
        .slice_end
        .load(Ordering::Relaxed)
        .min(crate::time::next_deadline())
        .min(crate::profile::deadline(this));
    time::set_timer((deadline != u64::MAX).then_some(deadline));
    cpu::irq_restore(irq);
}

/// The longest an idle CPU stays awake looking for work before it halts,
/// in nanoseconds. Nothing unless the command line says otherwise: what it
/// saves depends on what a halt costs on the host, and where a halt is
/// cheap it only takes a processor from the host.
static POLL_MAX_NS: AtomicU64 = AtomicU64::new(0);
/// The shortest such wait worth making.
const POLL_MIN_NS: u64 = 10_000;
/// A halt shorter than this was one worth waiting awake for.
const SHORT_HALT_NS: u64 = 200_000;

/// Sets the longest an idle CPU stays awake before it halts.
pub fn set_idle_poll(ns: u64) {
    POLL_MAX_NS.store(ns.min(10_000_000), Ordering::Relaxed);
}

/// The idle thread of a CPU: runs whatever becomes runnable, and halts the
/// CPU when nothing is.
///
/// A halt and the interrupt that ends it cost little on hardware and much
/// in a virtual machine, where each is a visit to the host; a thread woken
/// for a CPU that halted a moment ago pays both. So a CPU whose halts turn
/// out short stays awake a while before the next one, looking for work
/// itself, and other CPUs need not interrupt it meanwhile. How long it
/// stays awake follows what it sees: it doubles when a halt ends with work
/// sooner than [`SHORT_HALT_NS`] and halves when a halt lasts longer, down
/// to nothing: a machine with nothing to do halts at once and costs its
/// host nothing. It never passes what the `idle.poll=` option allows,
/// which is nothing unless the option is given.
pub fn idle_loop() -> ! {
    let mut window = 0u64;
    loop {
        cpu::irq_disable();
        if work_pending() || cpu::resched_pending() {
            cpu::irq_enable();
            schedule();
            continue;
        }
        if window != 0 {
            cpu::set_polling(true);
            cpu::irq_enable();
            let start = time::now_ns();
            let mut found = false;
            let own = &CPUS[cpu::id()].queued;
            while time::now_ns() - start < window {
                // Only what was given to this CPU: taking from another
                // one what it is about to run moves threads for nothing.
                if own.load(Ordering::Acquire) != 0 || cpu::resched_pending() {
                    found = true;
                    break;
                }
                core::hint::spin_loop();
            }
            cpu::set_polling(false);
            if found {
                continue;
            }
            cpu::irq_disable();
            if work_pending() || cpu::resched_pending() {
                cpu::irq_enable();
                continue;
            }
        }
        CPUS[cpu::id()].halts.fetch_add(1, Ordering::Relaxed);
        let halted = time::now_ns();
        // An interrupt that arrives from here on ends the wait at once.
        cpu::wait_for_interrupt();
        cpu::irq_enable();
        let slept = time::now_ns() - halted;
        CPUS[cpu::id()]
            .halted_ns
            .fetch_add(slept, Ordering::Relaxed);
        let most = POLL_MAX_NS.load(Ordering::Relaxed);
        if slept > SHORT_HALT_NS {
            window /= 2;
        } else if work_pending() || cpu::resched_pending() {
            window = (window * 2).max(POLL_MIN_NS);
        }
        window = window.min(most);
        if window < POLL_MIN_NS {
            window = 0;
        }
    }
}

/// Prints every thread and what each CPU is doing.
pub fn dump() {
    for (c, cpu) in CPUS.iter().enumerate().take(cpu::online()) {
        let current = cpu
            .current
            .try_lock()
            .and_then(|c| c.as_ref().map(|t| (t.tid, t.name.clone())));
        println!(
            "cpu{c}: running {:?}, {} queued, {} switches, {} halts ({} ms), {} timer writes, {} interrupts to other CPUs",
            current,
            cpu.queued.load(Ordering::Relaxed),
            cpu.switches.load(Ordering::Relaxed),
            cpu.halts.load(Ordering::Relaxed),
            cpu.halted_ns.load(Ordering::Relaxed) / 1_000_000,
            cpu::counts(c).0,
            cpu::counts(c).1
        );
    }
    let Some(threads) = THREADS.try_lock() else {
        println!("threads: table is locked");
        return;
    };
    for thread in threads.values().filter_map(Weak::upgrade) {
        println!(
            "thread {:4} {:10} cpu{} pid {:?} {}",
            thread.tid,
            thread.state_name(),
            thread.last_cpu.load(Ordering::Relaxed),
            thread.process.as_ref().map(|p| p.pid),
            thread.name
        );
    }
}
