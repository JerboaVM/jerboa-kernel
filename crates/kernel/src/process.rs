//! Processes and what a thread of one carries.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};

use jk_hal::sync::SpinLock;

use crate::fs::FdTable;
use crate::mm::AddressSpace;
use crate::sched::wait::{WaitQueue, Wake};
use crate::sched::{self, Thread, Tid};
use crate::signal::{self, ProcessSignals, SigInfo, ThreadSignals};
use crate::time::Periodic;
use jk_core::abi::errno::Errno;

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

/// Who a process runs as. Nothing is refused for it: every process of
/// the VM is the one application. It is what the application is told
/// when it asks, and who owns the files it makes.
#[derive(Clone, Default)]
pub struct Creds {
    /// Real, effective and saved user.
    pub uid: [u32; 3],
    /// Real, effective and saved group.
    pub gid: [u32; 3],
    /// Supplementary groups.
    pub groups: Vec<u32>,
}

/// Most supplementary groups (`NGROUPS_MAX` on Linux is 65536).
pub const MAX_GROUPS: usize = 1024;

/// The user and group the application starts as.
static START_AS: SpinLock<(u32, u32)> = SpinLock::new((0, 0));

/// Sets the user and group the application starts as: what the image
/// says, root otherwise.
pub fn start_as(uid: u32, gid: u32) {
    *START_AS.lock() = (uid, gid);
}

/// The user and group the application starts as.
pub fn starts_as() -> (u32, u32) {
    *START_AS.lock()
}

/// A working directory: in a volume, or in a folder of the host.
#[derive(Clone)]
pub enum Cwd {
    Disk(Arc<crate::fs::disk::Node>),
    Share(Arc<crate::fs::share::Share>, crate::fs::share::Names),
}

/// A running program: an address space and the threads that share it.
/// The flag of a scheduling policy that gives a forked child the normal
/// policy instead of its parent's.
pub const SCHED_RESET_ON_FORK: u32 = 0x4000_0000;

/// What `setrlimit` set: for each resource, how much of it (the soft
/// limit) and how far that may be raised (the hard one). The number of
/// descriptors is kept to; the others are kept and told.
pub struct Limits(SpinLock<[(u64, u64); Limits::COUNT]>);

impl Limits {
    pub const COUNT: usize = 16;
    pub const INFINITY: u64 = u64::MAX;
    pub const STACK: usize = 3;
    pub const NOFILE: usize = 7;

    pub fn get(&self, resource: usize) -> (u64, u64) {
        self.0.lock()[resource]
    }

    pub fn set(&self, resource: usize, limit: (u64, u64)) {
        self.0.lock()[resource] = limit;
    }
}

impl Default for Limits {
    fn default() -> Self {
        let mut limits = [(Self::INFINITY, Self::INFINITY); Self::COUNT];
        limits[Self::STACK].0 = crate::mm::space::STACK_SIZE as u64;
        limits[Self::NOFILE] = (crate::fs::MAX_FDS as u64, crate::fs::MAX_FDS as u64);
        Self(SpinLock::new(limits))
    }
}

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
    /// Its POSIX timers, which a copy made by `fork` does not have.
    pub timers: crate::timers::Timers,
    /// CPU time of the threads that have ended.
    pub dead_cpu_ns: AtomicU64,
    /// Set once the process is ending; its threads leave at their next
    /// return to user mode.
    exiting: AtomicBool,
    exit_code: AtomicI32,
    /// The signal that ended it, or 0 for one that left by itself.
    killed_by: AtomicU8,
    /// The process that made this one with `fork`; none for the first.
    /// Changed with [`TREE`] held.
    parent: SpinLock<Weak<Process>>,
    /// The parent's number, 0 for the first: what `getppid` answers,
    /// which programs ask often enough that it should cost nothing.
    ppid: AtomicU32,
    /// The processes this one made, until it has waited for them: the
    /// running ones and the ended ones. Changed with [`TREE`] held.
    children: SpinLock<Vec<Arc<Process>>>,
    /// Woken when a child ends.
    child_ended: WaitQueue,
    /// Set when the last thread has gone and the parent has not asked yet.
    ended: AtomicBool,
    /// The signal the parent gets when this one ends; 0 for none.
    exit_signal: AtomicU8,
    /// The signal this one gets when its parent ends (`PR_SET_PDEATHSIG`).
    pub parent_death_signal: AtomicU8,
    /// Process group and session.
    pub pgid: AtomicU32,
    pub sid: AtomicU32,
    /// CPU time of the children waited for.
    pub children_cpu_ns: AtomicU64,
    /// The nice value `setpriority` set, -20 to 19. Kept and told; every
    /// thread is scheduled alike.
    pub nice: AtomicI32,
    /// The scheduling policy (with `SCHED_RESET_ON_FORK`) in the high
    /// half and its priority in the low, as `sched_setscheduler` set them;
    /// kept and told, like `nice`.
    pub sched: AtomicU64,
    /// The System V segments attached, by address: the segment and the
    /// length of the mapping.
    pub attached: SpinLock<BTreeMap<usize, (u32, usize)>>,
    pub creds: SpinLock<Creds>,
    pub limits: Limits,
}

/// Every process there is, the ended ones nobody has waited for included.
static TABLE: SpinLock<BTreeMap<Tid, Arc<Process>>> = SpinLock::new(BTreeMap::new());
/// Held to change who is whose parent or child. Taken before the lists
/// it guards and before [`TABLE`].
static TREE: SpinLock<()> = SpinLock::new(());
/// The identifier of the first process: the application as it started.
static FIRST: AtomicU32 = AtomicU32::new(0);
/// Most processes at once. 1 is a kernel that does not make processes:
/// the default, changed by the image's `fork` capability.
static LIMIT: AtomicU32 = AtomicU32::new(1);

/// Lets the application make processes with `fork`, up to `most` at once
/// with the first.
pub fn allow_fork(most: u32) {
    LIMIT.store(most.max(1), Ordering::Relaxed);
}

/// Whether the application may make processes.
pub fn fork_allowed() -> bool {
    LIMIT.load(Ordering::Relaxed) > 1
}

/// The process with identifier `pid`: running, or ended and not waited
/// for.
pub fn find(pid: Tid) -> Option<Arc<Process>> {
    TABLE.lock().get(&pid).cloned()
}

/// Every process, in order of identifier.
pub fn all() -> Vec<Arc<Process>> {
    TABLE.lock().values().cloned().collect()
}

/// Which children a wait is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Which {
    Any,
    Pid(Tid),
    Group(Tid),
}

/// A child that ended, as `wait4` reports it.
pub struct Ended {
    pub pid: Tid,
    /// The exit code, or the signal that killed it.
    pub code: i32,
    pub killed_by: u8,
    pub cpu_ns: u64,
}

impl Ended {
    /// The status word of `wait4`.
    pub fn status(&self) -> i32 {
        if self.killed_by != 0 {
            i32::from(self.killed_by)
        } else {
            (self.code & 0xff) << 8
        }
    }
}

impl Process {
    /// The first process, with no threads yet: the application.
    pub fn new(pid: Tid, name: &str, space: Arc<AddressSpace>) -> Arc<Self> {
        let (uid, gid) = *START_AS.lock();
        let process = Arc::new(Self {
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
            timers: crate::timers::Timers::default(),
            dead_cpu_ns: AtomicU64::new(0),
            exiting: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
            killed_by: AtomicU8::new(0),
            parent: SpinLock::new(Weak::new()),
            ppid: AtomicU32::new(0),
            children: SpinLock::new(Vec::new()),
            child_ended: WaitQueue::new(),
            ended: AtomicBool::new(false),
            exit_signal: AtomicU8::new(0),
            parent_death_signal: AtomicU8::new(0),
            pgid: AtomicU32::new(pid),
            sid: AtomicU32::new(pid),
            children_cpu_ns: AtomicU64::new(0),
            nice: AtomicI32::new(0),
            sched: AtomicU64::new(0),
            attached: SpinLock::new(BTreeMap::new()),
            limits: Limits::default(),
            creds: SpinLock::new(Creds {
                uid: [uid; 3],
                gid: [gid; 3],
                groups: Vec::new(),
            }),
        });
        FIRST.store(pid, Ordering::Relaxed);
        TABLE.lock().insert(pid, process.clone());
        process
    }

    /// A copy of this process with `space`, a copy of its memory, and no
    /// threads yet: what `fork` makes. `exit_signal` is what this one is
    /// sent when the copy ends. `EAGAIN` at the limit of processes, or
    /// when this one is ending.
    pub fn fork(
        self: &Arc<Self>,
        pid: Tid,
        space: Arc<AddressSpace>,
        exit_signal: u8,
    ) -> Result<Arc<Self>, Errno> {
        let child = Arc::new(Self {
            pid,
            name: self.name.clone(),
            space,
            threads: SpinLock::new(Vec::new()),
            signals: self.signals.fork(),
            files: self.files.fork(),
            sigreturn: AtomicUsize::new(self.sigreturn_addr()),
            umask: AtomicU32::new(self.umask.load(Ordering::Relaxed)),
            cwd: SpinLock::new(self.cwd.lock().clone()),
            itimer: SpinLock::new(None),
            timers: crate::timers::Timers::default(),
            dead_cpu_ns: AtomicU64::new(0),
            exiting: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
            killed_by: AtomicU8::new(0),
            parent: SpinLock::new(Arc::downgrade(self)),
            ppid: AtomicU32::new(self.pid),
            children: SpinLock::new(Vec::new()),
            child_ended: WaitQueue::new(),
            ended: AtomicBool::new(false),
            exit_signal: AtomicU8::new(exit_signal),
            parent_death_signal: AtomicU8::new(0),
            pgid: AtomicU32::new(self.pgid.load(Ordering::Relaxed)),
            sid: AtomicU32::new(self.sid.load(Ordering::Relaxed)),
            children_cpu_ns: AtomicU64::new(0),
            nice: AtomicI32::new(self.nice.load(Ordering::Relaxed)),
            // A child is made with its parent's policy, or the normal one
            // when the parent asked for that with SCHED_RESET_ON_FORK.
            sched: AtomicU64::new(match self.sched.load(Ordering::Relaxed) {
                s if (s >> 32) as u32 & SCHED_RESET_ON_FORK != 0 => 0,
                s => s,
            }),
            attached: SpinLock::new(BTreeMap::new()),
            creds: SpinLock::new(self.creds.lock().clone()),
            limits: Limits(SpinLock::new(*self.limits.0.lock())),
        });
        {
            let _tree = TREE.lock();
            if self.exiting() {
                return Err(Errno::EAGAIN);
            }
            let mut table = TABLE.lock();
            if table.len() >= LIMIT.load(Ordering::Relaxed) as usize {
                return Err(Errno::EAGAIN);
            }
            table.insert(pid, child.clone());
            self.children.lock().push(child.clone());
        }
        // What the copy of the memory has attached, the copy has
        // attached. A segment detached here since the memory was copied
        // is mapped in the copy all the same, so it is counted from what
        // is attached now and corrected for nobody: the count is for
        // programs to read, and the memory lives by its references.
        let attached = self.attached.lock().clone();
        for (id, _) in attached.values() {
            crate::mm::shm::segment_inherit(*id);
        }
        *child.attached.lock() = attached;
        Ok(child)
    }

    /// Takes back a copy that never got a thread: `fork` failed after
    /// making it.
    pub fn abandon(self: &Arc<Self>) {
        self.files.close_all();
        self.release_memory();
        let _tree = TREE.lock();
        if let Some(parent) = self.parent() {
            parent.children.lock().retain(|c| !Arc::ptr_eq(c, self));
        }
        TABLE.lock().remove(&self.pid);
    }

    /// The user and group of a file this process makes.
    pub fn owner_of_new_files(&self) -> (u32, u32) {
        let creds = self.creds.lock();
        (creds.uid[1], creds.gid[1])
    }

    /// Gives back the memory of a process that has no threads left.
    fn release_memory(&self) {
        let attached = core::mem::take(&mut *self.attached.lock());
        for (id, _) in attached.values() {
            crate::mm::shm::segment_detach(*id, self.pid);
        }
        self.space.clear();
    }

    /// The process that made this one, if it is still there.
    pub fn parent(&self) -> Option<Arc<Process>> {
        self.parent.lock().upgrade()
    }

    /// The number of the process that made this one, or that took it
    /// over; 0 for the first.
    pub fn ppid(&self) -> u32 {
        self.ppid.load(Ordering::Relaxed)
    }

    /// Whether this is the application as it started. When it ends the
    /// VM ends.
    pub fn is_first(&self) -> bool {
        self.pid == FIRST.load(Ordering::Relaxed)
    }

    /// Whether the last thread has gone.
    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }

    /// Ends the process as a signal that nobody handles does.
    pub fn kill_by(&self, sig: u8) {
        self.finish(128 + i32::from(sig), sig);
    }

    /// Takes a child that has ended and that `which` names, waiting for
    /// one unless `nohang`. `Ok(None)` when none has ended and the caller
    /// would not wait; `ECHILD` when there is no such child. With `keep`
    /// the child stays to be waited for again (`WNOWAIT`).
    pub fn wait_child(
        self: &Arc<Self>,
        which: Which,
        nohang: bool,
        keep: bool,
    ) -> Result<Option<Ended>, Errno> {
        loop {
            let mut any = false;
            let found = {
                let _tree = TREE.lock();
                let mut children = self.children.lock();
                let at = children.iter().position(|c| {
                    let named = match which {
                        Which::Any => true,
                        Which::Pid(pid) => c.pid == pid,
                        Which::Group(pgid) => c.pgid.load(Ordering::Relaxed) == pgid,
                    };
                    any |= named;
                    named && c.ended()
                });
                at.map(|at| {
                    let child = if keep {
                        children[at].clone()
                    } else {
                        let child = children.remove(at);
                        TABLE.lock().remove(&child.pid);
                        child
                    };
                    Ended {
                        pid: child.pid,
                        code: child.exit_code(),
                        killed_by: child.killed_by.load(Ordering::Acquire),
                        cpu_ns: child.cpu_time() + child.children_cpu_ns.load(Ordering::Relaxed),
                    }
                })
            };
            if let Some(ended) = found {
                if !keep {
                    self.children_cpu_ns
                        .fetch_add(ended.cpu_ns, Ordering::Relaxed);
                }
                return Ok(Some(ended));
            }
            if !any {
                return Err(Errno::ECHILD);
            }
            if nohang {
                return Ok(None);
            }
            // Any child that ends wakes this; which one it was is looked
            // at again above, and so is whether there is still one.
            let wake = self.child_ended.wait(None, true, || {
                let (any, ended) = self.children_named(which);
                ended || !any
            });
            if wake == Wake::Interrupted {
                return Err(Errno::ERESTARTSYS);
            }
        }
    }

    /// Whether there is a child that `which` names, and whether one of
    /// them has ended.
    fn children_named(&self, which: Which) -> (bool, bool) {
        let mut found = (false, false);
        for c in self.children.lock().iter() {
            let named = match which {
                Which::Any => true,
                Which::Pid(pid) => c.pid == pid,
                Which::Group(pgid) => c.pgid.load(Ordering::Relaxed) == pgid,
            };
            found.0 |= named;
            found.1 |= named && c.ended();
        }
        found
    }

    /// The children, running or ended.
    pub fn children(&self) -> Vec<Arc<Process>> {
        self.children.lock().clone()
    }

    /// What is left to do when the last thread has gone, for a process
    /// that is not the first: its memory goes now, its children pass to
    /// the first process, and its parent is told.
    fn end(self: &Arc<Self>) {
        self.release_memory();
        let first = find(FIRST.load(Ordering::Relaxed));
        let (parent, orphans) = {
            let _tree = TREE.lock();
            let orphans = core::mem::take(&mut *self.children.lock());
            if let Some(first) = &first {
                for orphan in &orphans {
                    *orphan.parent.lock() = Arc::downgrade(first);
                    orphan.ppid.store(first.pid, Ordering::Relaxed);
                }
                first.children.lock().extend(orphans.iter().cloned());
            }
            self.ended.store(true, Ordering::Release);
            (self.parent(), orphans)
        };
        for orphan in &orphans {
            let sig = orphan.parent_death_signal.load(Ordering::Relaxed);
            if sig != 0 {
                signal::send_process(orphan, SigInfo::user(sig, signal::SI_USER, self.pid));
            }
        }
        if let Some(first) = &first
            && orphans.iter().any(|o| o.ended())
        {
            first.child_ended.wake_all();
        }
        let Some(parent) = parent else {
            TABLE.lock().remove(&self.pid);
            return;
        };
        if parent.signals.discards_children() {
            // The parent said it does not want to hear: nobody will wait.
            let _tree = TREE.lock();
            parent.children.lock().retain(|c| !Arc::ptr_eq(c, self));
            TABLE.lock().remove(&self.pid);
        } else {
            let sig = self.exit_signal.load(Ordering::Relaxed);
            if sig != 0 {
                let killed = self.killed_by.load(Ordering::Acquire);
                signal::send_process(
                    &parent,
                    SigInfo::child(sig, self.pid, self.exit_code(), killed),
                );
            }
        }
        parent.child_ended.wake_all();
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
        self.finish(code, 0);
    }

    fn finish(&self, code: i32, sig: u8) {
        let threads = {
            let threads = self.threads.lock();
            if self.exiting.swap(true, Ordering::AcqRel) {
                return;
            }
            self.exit_code.store(code, Ordering::Release);
            self.killed_by.store(sig, Ordering::Release);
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
/// process ends; and the VM with it, when the process is the first.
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
            futex::wake(&process.space, false, clear_tid, 1, u32::MAX);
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
        process.timers.clear();
        process.files.close_all();
        crate::fs::lock::process_gone(process.pid);
        if process.is_first() {
            // One application per VM: with it go the processes it made.
            crate::shutdown(code);
        }
        process.end();
    }
    drop(process);
    drop(me);
    sched::exit_current()
}
