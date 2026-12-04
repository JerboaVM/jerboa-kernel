//! Processes.

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use crate::mm::AddressSpace;
use crate::sched::Tid;

/// A running program: an address space and the threads that share it.
pub struct Process {
    pub pid: Tid,
    pub name: String,
    pub space: Arc<AddressSpace>,
    /// Set once the process is ending; its threads leave at their next
    /// return to user mode.
    exiting: AtomicBool,
    exit_code: AtomicI32,
}

impl Process {
    /// A process with no threads yet.
    pub fn new(pid: Tid, name: &str, space: Arc<AddressSpace>) -> Arc<Self> {
        Arc::new(Self { pid, name: name.into(), space, exiting: AtomicBool::new(false), exit_code: AtomicI32::new(0) })
    }

    /// Starts the end of the process with `code`. The first call wins.
    pub fn begin_exit(&self, code: i32) {
        if !self.exiting.swap(true, Ordering::AcqRel) {
            self.exit_code.store(code, Ordering::Release);
        }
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
