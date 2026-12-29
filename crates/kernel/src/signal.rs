//! Signals.
//!
//! A signal is sent to a thread or to a process, waits as pending while it
//! is blocked, and is acted on when its target next returns to user mode:
//! ignored, fatal to the process, or delivered by pushing a frame on the
//! user stack that runs the handler and returns through `rt_sigreturn`.
//!
//! There is no job control: with one application and no terminal, the
//! stop signals are ignored unless the application handles them.

use alloc::sync::Arc;
use alloc::vec::Vec;

use jk_core::abi::errno::Errno;
use jk_hal::TrapFrame;
use jk_hal::sync::SpinLock;

use crate::process::Process;
use crate::sched::{self, Thread};
use crate::{arch, klog, trace};

/// Signals are numbered 1 to 64; signal `n` is bit `n - 1` of a set.
pub const NSIG: usize = 64;

pub const SIGILL: u8 = 4;
pub const SIGTRAP: u8 = 5;
pub const SIGABRT: u8 = 6;
pub const SIGBUS: u8 = 7;
pub const SIGFPE: u8 = 8;
pub const SIGKILL: u8 = 9;
pub const SIGSEGV: u8 = 11;
pub const SIGPIPE: u8 = 13;
pub const SIGALRM: u8 = 14;
pub const SIGTERM: u8 = 15;
pub const SIGCHLD: u8 = 17;
pub const SIGCONT: u8 = 18;
pub const SIGSTOP: u8 = 19;
pub const SIGTSTP: u8 = 20;
pub const SIGTTIN: u8 = 21;
pub const SIGTTOU: u8 = 22;
pub const SIGURG: u8 = 23;
pub const SIGVTALRM: u8 = 26;
pub const SIGPROF: u8 = 27;
pub const SIGWINCH: u8 = 28;

pub const SIG_DFL: usize = 0;
pub const SIG_IGN: usize = 1;

pub const SA_NOCLDWAIT: u64 = 0x2;
pub const SA_SIGINFO: u64 = 0x4;
pub const SA_ONSTACK: u64 = 0x0800_0000;
pub const SA_RESTART: u64 = 0x1000_0000;
pub const SA_NODEFER: u64 = 0x4000_0000;
pub const SA_RESETHAND: u64 = 0x8000_0000;
pub const SA_RESTORER: u64 = 0x0400_0000;

pub const SS_ONSTACK: u32 = 1;
pub const SS_DISABLE: u32 = 2;
/// Smallest alternate stack `sigaltstack` accepts.
pub const MINSIGSTKSZ: usize = 2048;

/// `si_code` values.
pub const SI_USER: i32 = 0;
pub const SI_KERNEL: i32 = 0x80;
pub const SI_TIMER: i32 = -2;
pub const SI_TKILL: i32 = -6;
pub const SEGV_MAPERR: i32 = 1;
pub const SEGV_ACCERR: i32 = 2;
/// `si_code` of a `SIGBUS` for memory that is mapped and cannot be had.
pub const BUS_ADRERR: i32 = 2;

/// The bit of signal `sig` in a set.
pub const fn bit(sig: u8) -> u64 {
    1 << (sig - 1)
}

/// Signals no mask can block and no handler can catch.
const UNBLOCKABLE: u64 = bit(SIGKILL) | bit(SIGSTOP);

/// What `rt_sigaction` sets for one signal.
#[derive(Clone, Copy, Default)]
pub struct SigAction {
    pub handler: usize,
    pub flags: u64,
    pub restorer: usize,
    pub mask: u64,
}

/// What comes with a signal: Linux's `siginfo_t`, as far as it is used.
#[derive(Clone, Copy, Debug)]
pub struct SigInfo {
    pub signo: u8,
    pub code: i32,
    /// The three words after the header: sender pid and uid for a signal
    /// sent with `kill`, the address for a fault, the timer id and value
    /// for a timer.
    pub fields: [u64; 3],
}

impl SigInfo {
    /// A signal sent by the application to itself (`kill`, `tgkill`).
    pub fn user(signo: u8, code: i32, pid: u32) -> Self {
        Self {
            signo,
            code,
            fields: [u64::from(pid), 0, 0],
        }
    }

    /// `SIGCHLD` and the like: the child `pid` ended with `code`, or was
    /// killed by signal `killed_by`.
    pub fn child(signo: u8, pid: u32, code: i32, killed_by: u8) -> Self {
        const CLD_EXITED: i32 = 1;
        const CLD_KILLED: i32 = 2;
        let (why, status) = if killed_by != 0 {
            (CLD_KILLED, i32::from(killed_by))
        } else {
            (CLD_EXITED, code)
        };
        Self {
            signo,
            code: why,
            // si_pid and si_uid, then si_status.
            fields: [u64::from(pid), u64::from(status as u32), 0],
        }
    }

    /// A signal the kernel raises on its own account.
    pub fn kernel(signo: u8) -> Self {
        Self {
            signo,
            code: SI_KERNEL,
            fields: [0; 3],
        }
    }

    /// A fault at `addr`.
    pub fn fault(signo: u8, code: i32, addr: usize) -> Self {
        Self {
            signo,
            code,
            fields: [addr as u64, 0, 0],
        }
    }

    /// The 128 bytes of `siginfo_t`.
    pub fn to_bytes(&self) -> [u8; 128] {
        let mut out = [0u8; 128];
        out[0..4].copy_from_slice(&i32::from(self.signo).to_le_bytes());
        out[8..12].copy_from_slice(&self.code.to_le_bytes());
        for (i, field) in self.fields.iter().enumerate() {
            out[16 + i * 8..24 + i * 8].copy_from_slice(&field.to_le_bytes());
        }
        out
    }
}

/// Signals waiting to be acted on.
#[derive(Default)]
pub struct Pending {
    set: u64,
    /// One entry per pending standard signal; real-time signals (32 and
    /// up) queue every instance, up to a bound.
    queue: Vec<SigInfo>,
}

/// Most signals one queue holds: a program that sends real-time signals to
/// a target that never takes them must not use up the kernel's memory.
const MAX_QUEUED: usize = 256;

impl Pending {
    pub fn set(&self) -> u64 {
        self.set
    }

    fn add(&mut self, info: SigInfo) {
        let b = bit(info.signo);
        if info.signo < 32 && self.set & b != 0 {
            return;
        }
        if self.queue.len() < MAX_QUEUED {
            self.queue.push(info);
            self.set |= b;
        }
    }

    /// Takes the lowest-numbered pending signal that is in `wanted`.
    fn take(&mut self, wanted: u64) -> Option<SigInfo> {
        let ready = self.set & wanted;
        if ready == 0 {
            return None;
        }
        let signo = ready.trailing_zeros() as u8 + 1;
        let at = self.queue.iter().position(|i| i.signo == signo)?;
        let info = self.queue.remove(at);
        if !self.queue.iter().any(|i| i.signo == signo) {
            self.set &= !bit(signo);
        }
        Some(info)
    }

    /// Drops every pending instance of the signals in `which`.
    fn discard(&mut self, which: u64) {
        self.queue.retain(|i| bit(i.signo) & which == 0);
        self.set &= !which;
    }
}

/// The alternate signal stack of a thread (`sigaltstack`).
#[derive(Clone, Copy, Default)]
pub struct AltStack {
    pub sp: usize,
    pub size: usize,
    pub disabled: bool,
}

impl AltStack {
    pub fn contains(&self, sp: usize) -> bool {
        !self.disabled && self.size != 0 && sp > self.sp && sp <= self.sp + self.size
    }

    /// The `ss_flags` a `sigaltstack` query reports while running at `sp`.
    pub fn flags(&self, sp: usize) -> u32 {
        if self.disabled || self.size == 0 {
            SS_DISABLE
        } else if self.contains(sp) {
            SS_ONSTACK
        } else {
            0
        }
    }
}

/// The signal state of one thread.
pub struct ThreadSignals {
    pub mask: u64,
    pub pending: Pending,
    pub altstack: AltStack,
    /// The mask to go back to after a call that replaced it for its own
    /// duration (`rt_sigsuspend`, `ppoll`, `epoll_pwait`).
    pub saved_mask: Option<u64>,
}

impl Default for ThreadSignals {
    fn default() -> Self {
        Self {
            mask: 0,
            pending: Pending::default(),
            altstack: AltStack {
                sp: 0,
                size: 0,
                disabled: true,
            },
            saved_mask: None,
        }
    }
}

/// The signal state the threads of a process share.
pub struct ProcessSignals {
    actions: SpinLock<[SigAction; NSIG]>,
    pending: SpinLock<Pending>,
}

impl Default for ProcessSignals {
    fn default() -> Self {
        Self {
            actions: SpinLock::new(
                [SigAction {
                    handler: SIG_DFL,
                    flags: 0,
                    restorer: 0,
                    mask: 0,
                }; NSIG],
            ),
            pending: SpinLock::new(Pending::default()),
        }
    }
}

impl ProcessSignals {
    /// What a new process starts with: the actions of the one that made
    /// it, and nothing pending.
    pub fn fork(&self) -> Self {
        Self {
            actions: SpinLock::new(*self.actions.lock()),
            pending: SpinLock::new(Pending::default()),
        }
    }

    /// Whether the process has said it will not wait for its children
    /// (`SIGCHLD` set to be ignored, or `SA_NOCLDWAIT`).
    pub fn discards_children(&self) -> bool {
        let action = self.action(SIGCHLD);
        action.handler == SIG_IGN || action.flags & SA_NOCLDWAIT != 0
    }

    pub fn action(&self, sig: u8) -> SigAction {
        self.actions.lock()[sig as usize - 1]
    }

    /// Replaces the action of `sig` and returns the old one.
    pub fn set_action(&self, sig: u8, action: SigAction) -> SigAction {
        let old = core::mem::replace(&mut self.actions.lock()[sig as usize - 1], action);
        // Setting a signal to be ignored discards what is pending of it.
        if ignored(&action, sig) {
            self.pending.lock().discard(bit(sig));
        }
        old
    }

    pub fn pending_set(&self) -> u64 {
        self.pending.lock().set()
    }
}

enum Default_ {
    Ignore,
    Terminate,
}

fn default_action(sig: u8) -> Default_ {
    match sig {
        SIGCHLD | SIGURG | SIGWINCH | SIGCONT | SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => {
            Default_::Ignore
        }
        _ => Default_::Terminate,
    }
}

/// Whether a signal with this action does nothing when it arrives.
fn ignored(action: &SigAction, sig: u8) -> bool {
    if bit(sig) & UNBLOCKABLE != 0 {
        return sig == SIGSTOP;
    }
    action.handler == SIG_IGN
        || (action.handler == SIG_DFL && matches!(default_action(sig), Default_::Ignore))
}

/// Works out again whether `thread` has a signal it can take, after its
/// mask or what is pending changed.
pub fn recalc(thread: &Thread) {
    let Some(process) = &thread.process else {
        return;
    };
    let signals = thread.user.signals.lock();
    let deliverable = (signals.pending.set() | process.signals.pending_set()) & !signals.mask;
    thread.user.set_attention(deliverable != 0);
}

/// Sends a signal to one thread.
pub fn send_thread(thread: &Arc<Thread>, info: SigInfo) {
    let Some(process) = &thread.process else {
        return;
    };
    let action = process.signals.action(info.signo);
    let blocked = {
        let mut signals = thread.user.signals.lock();
        let blocked = signals.mask & bit(info.signo) != 0;
        // A signal that would do nothing is not kept, unless it is blocked:
        // its action may have changed by the time it is unblocked.
        if ignored(&action, info.signo) && !blocked {
            return;
        }
        signals.pending.add(info);
        blocked
    };
    crate::fs::signalfd::arrived(info.signo);
    trace!(
        Proc,
        "signal {} to thread {}{}",
        info.signo,
        thread.tid,
        if blocked { " (blocked)" } else { "" }
    );
    if !blocked {
        thread.user.set_attention(true);
        sched::kick(thread);
    }
}

/// Sends a signal to a process: any one thread that does not block it
/// takes it.
pub fn send_process(process: &Arc<Process>, info: SigInfo) {
    let b = bit(info.signo);
    if ignored(&process.signals.action(info.signo), info.signo)
        && process
            .threads()
            .iter()
            .any(|t| t.user.signals.lock().mask & b == 0)
    {
        return;
    }
    // Pending first, and who takes it after: a thread that unblocks it in
    // between, as the C library does on both sides of a `fork`, finds it.
    process.signals.pending.lock().add(info);
    crate::fs::signalfd::arrived(info.signo);
    trace!(Proc, "signal {} to process {}", info.signo, process.pid);
    offer(process, b);
}

/// Tells a thread that does not block the signal of bit `b`, pending for
/// the process, that it has a signal to take.
fn offer(process: &Process, b: u64) {
    for thread in process.threads() {
        // Under the thread's lock, which `recalc` holds from its look at
        // what is pending until it writes what it found.
        let signals = thread.user.signals.lock();
        if signals.mask & b == 0 {
            thread.user.set_attention(true);
            drop(signals);
            sched::kick(&thread);
            return;
        }
    }
}

/// Raises a signal for something the running thread just did (a fault).
/// Such a signal cannot be ignored or blocked: if the program has no
/// handler ready for it, the process dies. Returns whether a handler will
/// run.
pub fn force(info: SigInfo) -> bool {
    let me = sched::current();
    let Some(process) = me.process.clone() else {
        return false;
    };
    let action = process.signals.action(info.signo);
    let mut signals = me.user.signals.lock();
    let blocked = signals.mask & bit(info.signo) != 0;
    if blocked || action.handler == SIG_IGN || action.handler == SIG_DFL {
        drop(signals);
        process.kill_by(info.signo);
        return false;
    }
    signals.pending.add(info);
    drop(signals);
    me.user.set_attention(true);
    true
}

/// Acts on the signals the running thread can take. Called on the way back
/// to user mode, with `frame` holding the registers it returns with.
pub fn deliver(frame: &mut TrapFrame) {
    let me = sched::current();
    let Some(process) = me.process.clone() else {
        return;
    };
    let mut restart = me.user.take_restart();
    while !process.exiting() {
        let (info, mask_to_save, altstack) = {
            let mut signals = me.user.signals.lock();
            let wanted = !signals.mask;
            let info = signals
                .pending
                .take(wanted)
                .or_else(|| process.signals.pending.lock().take(wanted));
            let Some(info) = info else {
                // Nothing left: a mask replaced for the duration of one
                // call goes back to what it was.
                if let Some(saved) = signals.saved_mask.take() {
                    signals.mask = saved;
                }
                break;
            };
            (
                info,
                signals.saved_mask.unwrap_or(signals.mask),
                signals.altstack,
            )
        };
        let sig = info.signo;
        let action = {
            let mut actions = process.signals.actions.lock();
            let action = actions[sig as usize - 1];
            if action.flags & SA_RESETHAND != 0 && action.handler > SIG_IGN {
                actions[sig as usize - 1] = SigAction::default();
            }
            action
        };
        if bit(sig) & UNBLOCKABLE == 0 && action.handler > SIG_IGN {
            // The handler decides what becomes of the interrupted call.
            if let Some((nr, arg0, eintr)) = restart.take() {
                if action.flags & SA_RESTART != 0 && !eintr {
                    frame.restart_syscall(nr, arg0);
                } else {
                    frame.set_return(Errno::EINTR.to_return());
                }
            }
            trace!(
                Proc,
                "deliver signal {sig} to thread {} at {:#x}", me.tid, action.handler
            );
            if arch::signal::push_frame(
                frame,
                &action,
                &info,
                mask_to_save,
                &altstack,
                process.sigreturn_addr(),
            )
            .is_err()
            {
                // No room for the frame: the stack is gone. Linux kills
                // the process with SIGSEGV here.
                klog!(
                    "{} (pid {}): no stack to deliver signal {sig}",
                    process.name,
                    process.pid
                );
                process.kill_by(SIGSEGV);
                break;
            }
            let mut signals = me.user.signals.lock();
            signals.saved_mask = None;
            signals.mask |= action.mask;
            if action.flags & SA_NODEFER == 0 {
                signals.mask |= bit(sig);
            }
            signals.mask &= !UNBLOCKABLE;
            continue;
        }
        if ignored(&action, sig) {
            continue;
        }
        klog!(
            "{} (pid {}): killed by signal {sig}",
            process.name,
            process.pid
        );
        process.kill_by(sig);
    }
    // No handler ran: the interrupted call simply runs again.
    if let Some((nr, arg0, _)) = restart
        && !process.exiting()
    {
        frame.restart_syscall(nr, arg0);
    }
    recalc(&me);
}

/// `rt_sigreturn`: puts back what the handler's frame saved.
pub fn sigreturn(frame: &mut TrapFrame) -> Result<(), Errno> {
    let me = sched::current();
    let (mask, altstack) = arch::signal::pop_frame(frame)?;
    {
        let mut signals = me.user.signals.lock();
        signals.mask = mask & !UNBLOCKABLE;
        signals.altstack = altstack;
    }
    recalc(&me);
    Ok(())
}

/// `rt_sigprocmask`. Returns the old mask.
pub fn change_mask(how: usize, set: Option<u64>) -> Result<u64, Errno> {
    const SIG_BLOCK: usize = 0;
    const SIG_UNBLOCK: usize = 1;
    const SIG_SETMASK: usize = 2;
    let me = sched::current();
    let (old, now) = {
        let mut signals = me.user.signals.lock();
        let old = signals.mask;
        if let Some(set) = set {
            signals.mask = match how {
                SIG_BLOCK => old | set,
                SIG_UNBLOCK => old & !set,
                SIG_SETMASK => set,
                _ => return Err(Errno::EINVAL),
            } & !UNBLOCKABLE;
        }
        (old, signals.mask)
    };
    if set.is_some() {
        recalc(&me);
        // One this thread was told to take and now blocks is for another.
        if let Some(process) = &me.process {
            let mut left = process.signals.pending_set() & now & !old;
            while left != 0 {
                offer(process, left.isolate_lowest_one());
                left &= left - 1;
            }
        }
    }
    Ok(old)
}

/// Replaces the running thread's mask until its next return to user mode
/// that delivers no signal, or until a handler returns: what `ppoll`,
/// `epoll_pwait` and `rt_sigsuspend` do with their mask argument.
pub fn set_temporary_mask(mask: u64) {
    let me = sched::current();
    {
        let mut signals = me.user.signals.lock();
        if signals.saved_mask.is_none() {
            signals.saved_mask = Some(signals.mask);
        }
        signals.mask = mask & !UNBLOCKABLE;
    }
    recalc(&me);
}

/// The signals pending for the running thread, blocked or not.
pub fn pending() -> u64 {
    let me = sched::current();
    let own = me.user.signals.lock().pending.set();
    own | me.process.as_ref().map_or(0, |p| p.signals.pending_set())
}

/// Takes a pending signal of `set` without running its handler, waiting
/// until `deadline` for one to arrive (`rt_sigtimedwait`).
pub fn wait_for(set: u64, deadline: Option<u64>) -> Result<SigInfo, Errno> {
    let me = sched::current();
    let process = me.process.clone().ok_or(Errno::ESRCH)?;
    let set = set & !UNBLOCKABLE;
    let take = || {
        let mut signals = me.user.signals.lock();
        signals
            .pending
            .take(set)
            .or_else(|| process.signals.pending.lock().take(set))
    };
    if let Some(info) = take() {
        recalc(&me);
        return Ok(info);
    }
    // Let the awaited signals through for the length of the wait, so that
    // their arrival wakes this thread; they are taken here, not delivered.
    let old = {
        let mut signals = me.user.signals.lock();
        let old = signals.mask;
        signals.mask &= !set;
        old
    };
    recalc(&me);
    let outcome = sched::wait::WaitQueue::new().wait(deadline, true, || false);
    let info = take();
    me.user.signals.lock().mask = old;
    recalc(&me);
    match (info, outcome) {
        (Some(info), _) => Ok(info),
        (None, sched::wait::Wake::TimedOut) => Err(Errno::EAGAIN),
        (None, _) => Err(Errno::EINTR),
    }
}

/// Takes a pending signal of `set` from the running thread without
/// running its handler: what a read of a `signalfd` does.
pub fn take_pending(set: u64) -> Option<SigInfo> {
    let me = sched::current();
    let process = me.process.clone()?;
    let set = set & !UNBLOCKABLE;
    let info = {
        let mut signals = me.user.signals.lock();
        signals
            .pending
            .take(set)
            .or_else(|| process.signals.pending.lock().take(set))
    };
    if info.is_some() {
        recalc(&me);
    }
    info
}

/// Whether `info` is of a child that ended (`SIGCHLD`).
pub fn from_child(info: &SigInfo) -> bool {
    info.signo == SIGCHLD
}

/// Sleeps until the thread has a signal to act on (`rt_sigsuspend`,
/// `pause`).
pub fn suspend(mask: Option<u64>) {
    if let Some(mask) = mask {
        set_temporary_mask(mask);
    }
    sched::wait::WaitQueue::new().wait(None, true, || false);
}
