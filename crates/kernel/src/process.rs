//! Processes and what a thread of one carries.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use jk_hal::sync::SpinLock;

use crate::fs::FdTable;
use crate::mm::AddressSpace;
use crate::sched::{self, Thread, Tid};
use crate::signal::{ProcessSignals, ThreadSignals};
use crate::time::Periodic;
use crate::{futex, uaccess};

/// What a thread of a process has besides its registers.
pub struct UserThread {
    /// Signal mask, pending signals and alternate stack.
    pub signals: SpinLock<ThreadSignals>,
    /// Set when a signal may be deliverable: what a sleeping thread checks
    /// without taking the lock.
    attention: AtomicBool,
    /// Set when the thread has called `exit`.
    exiting: AtomicBool,
    exit_code: AtomicI32,
    /// Where to store zero and wake a futex when the thread ends
    /// (`set_tid_address`, `CLONE_CHILD_CLEARTID`); 0 for nowhere.
    pub clear_tid: AtomicUsize,
    /// Head of the robust futex list (`set_robust_list`).
    pub robust_list: AtomicUsize,
    /// The system call to run again if the signal that interrupted it
    /// allows: its number, its first argument, and whether a handler that
    /// runs always ends it with `EINTR` whatever `SA_RESTART` says.
    restart: SpinLock<Option<(usize, usize, bool)>>,
    /// The thread's name (`PR_SET_NAME`), NUL-padded.
    pub comm: SpinLock<[u8; 16]>,
}

impl Default for UserThread {
    fn default() -> Self {
        Self {
            signals: SpinLock::new(ThreadSignals::default()),
            attention: AtomicBool::new(false),
            exiting: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
            clear_tid: AtomicUsize::new(0),
            robust_list: AtomicUsize::new(0),
            restart: SpinLock::new(None),
            comm: SpinLock::new([0; 16]),
        }
    }
}

impl UserThread {
    /// Whether the thread should leave a wait: a signal to handle, or its
    /// own end.
    pub fn wants_attention(&self) -> bool {
        self.attention.load(Ordering::Acquire) || self.exiting.load(Ordering::Acquire)
    }

    /// Whether a signal may be deliverable.
    pub fn signal_pending(&self) -> bool {
        self.attention.load(Ordering::Acquire)
    }

    pub fn set_attention(&self, on: bool) {
        self.attention.store(on, Ordering::Release);
    }

    /// Marks the thread as ending with `code` (`exit`).
    pub fn begin_exit(&self, code: i32) {
        self.exit_code.store(code, Ordering::Release);
        self.exiting.store(true, Ordering::Release);
    }

    pub fn exiting(&self) -> bool {
        self.exiting.load(Ordering::Acquire)
    }

    /// Remembers the system call that was interrupted.
    pub fn set_restart(&self, nr: usize, arg0: usize, eintr_on_handler: bool) {
        *self.restart.lock() = Some((nr, arg0, eintr_on_handler));
    }

    pub fn take_restart(&self) -> Option<(usize, usize, bool)> {
        self.restart.lock().take()
    }
}

/// A working directory: in a volume, or in a folder of the host.
#[derive(Clone)]
pub enum Cwd {
    Disk(Arc<crate::fs::disk::Node>),
    Share(Arc<crate::fs::share::Share>, crate::fs::share::Names),
}

/// A running program: an address space and the threads that share it.
pub struct Process {
    pub pid: Tid,
    pub name: String,
    pub space: Arc<AddressSpace>,
    /// The threads that have not ended yet.
    threads: SpinLock<Vec<Arc<Thread>>>,
    pub signals: ProcessSignals,
    pub files: FdTable,
    /// Address of the code a signal handler returns to when the handler
    /// names none; 0 if the program has no such page.
    pub sigreturn: AtomicUsize,
    /// File mode creation mask.
    pub umask: AtomicU32,
    /// The working directory; `None` is the root.
    pub cwd: SpinLock<Option<Cwd>>,
    /// The `ITIMER_REAL` timer, once the program has used it.
    pub itimer: SpinLock<Option<Arc<Periodic>>>,
    /// CPU time of the threads that have ended.
    pub dead_cpu_ns: AtomicU64,
    /// Set once the process is ending; its threads leave at their next
    /// return to user mode.
    exiting: AtomicBool,
    exit_code: AtomicI32,
}

impl Process {
    /// A process with no threads yet.
    pub fn new(pid: Tid, name: &str, space: Arc<AddressSpace>) -> Arc<Self> {
        Arc::new(Self {
            pid,
            name: name.into(),
            space,
            threads: SpinLock::new(Vec::new()),
            signals: ProcessSignals::default(),
            files: FdTable::with_console(),
            sigreturn: AtomicUsize::new(0),
            umask: AtomicU32::new(0o022),
            cwd: SpinLock::new(None),
            itimer: SpinLock::new(None),
            dead_cpu_ns: AtomicU64::new(0),
            exiting: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
        })
    }

    /// Adds a thread. Refused once the process is ending.
    pub fn add_thread(&self, thread: &Arc<Thread>) -> bool {
        let mut threads = self.threads.lock();
        if self.exiting() {
            return false;
        }
        threads.push(thread.clone());
        true
    }

    /// The live threads.
    pub fn threads(&self) -> Vec<Arc<Thread>> {
        self.threads.lock().clone()
    }

    /// The live thread with identifier `tid`.
    pub fn thread(&self, tid: Tid) -> Option<Arc<Thread>> {
        self.threads.lock().iter().find(|t| t.tid == tid).cloned()
    }

    /// Number of live threads.
    pub fn thread_count(&self) -> usize {
        self.threads.lock().len()
    }

    /// Starts the end of the process with `code`. The first call wins.
    /// Every thread leaves at its next return to user mode; sleeping ones
    /// are woken for it.
    pub fn begin_exit(&self, code: i32) {
        let threads = {
            let threads = self.threads.lock();
            if self.exiting.swap(true, Ordering::AcqRel) {
                return;
            }
            self.exit_code.store(code, Ordering::Release);
            threads.clone()
        };
        for thread in &threads {
            sched::kick(thread);
        }
    }

    /// Where a handler returns to when it names no restorer.
    pub fn sigreturn_addr(&self) -> usize {
        self.sigreturn.load(Ordering::Relaxed)
    }

    /// CPU time the process has used, in nanoseconds.
    pub fn cpu_time(&self) -> u64 {
        let live: u64 = self.threads.lock().iter().map(|t| t.cpu_time()).sum();
        live + self.dead_cpu_ns.load(Ordering::Relaxed)
    }

    /// Whether the process is ending.
    pub fn exiting(&self) -> bool {
        self.exiting.load(Ordering::Acquire)
    }

    /// The code the process ends with.
    pub fn exit_code(&self) -> i32 {
        self.exit_code.load(Ordering::Acquire)
    }
}

/// Ends the running user thread. When it is the last of its process the
/// process ends, and the VM with it: one application per VM.
pub fn exit_current_thread() -> ! {
    let me = sched::current();
    let Some(process) = me.process.clone() else {
        sched::exit_current()
    };
    // What `pthread_join` waits for: the kernel clears the thread's
    // identifier and wakes whoever sleeps on it. Pointless once the whole
    // process is going away.
    // Locks the thread dies holding go to their next waiter, marked as
    // left by a dead owner.
    let robust = me.user.robust_list.swap(0, Ordering::AcqRel);
    if robust != 0 && !process.exiting() {
        futex::exit_robust_list(&process.space, robust, me.tid);
    }
    let clear_tid = me.user.clear_tid.swap(0, Ordering::AcqRel);
    if clear_tid != 0 && !process.exiting() {
        // The thread's stack may already be unmapped; the address of the
        // identifier may be too. Neither is the kernel's problem.
        if uaccess::write_u32(clear_tid, 0).is_ok() {
            futex::wake(&process.space, clear_tid, 1, u32::MAX);
        }
    }
    process
        .dead_cpu_ns
        .fetch_add(me.cpu_time(), Ordering::Relaxed);
    let last = {
        let mut threads = process.threads.lock();
        threads.retain(|t| !Arc::ptr_eq(t, &me));
        threads.is_empty()
    };
    if last {
        // The last thread out decides the exit status unless `exit_group`
        // or a fatal signal already has.
        process.begin_exit(me.user.exit_code.load(Ordering::Acquire));
        let code = process.exit_code();
        // Stop the timer before the process goes: it holds no reference
        // to it, but there is nobody left to signal.
        process.itimer.lock().take();
        process.files.close_all();
        crate::shutdown(code);
    }
    drop(process);
    drop(me);
    sched::exit_current()
}
