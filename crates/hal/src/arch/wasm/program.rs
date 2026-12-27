//! Programs that are WebAssembly themselves.
//!
//! The host compiles the program's module and gives it a memory of its
//! own: nothing is emulated or translated, and what keeps the program out
//! of the kernel is the engine. The program's entry is a function in the
//! kernel's table, and its imports are functions of the kernel, so a call
//! either way is a plain call with no JavaScript in between (which could
//! not be suspended). A second small module, the bridge, is instantiated
//! with both memories and copies between them.
//!
//! One program per machine, in the first process. Addresses below
//! [`SPAN`] are the program's; above it are the pages the kernel itself
//! maps in the process, where it keeps what it passes to system calls.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use super::{LOOK, breathe, host, take_interrupts};
use crate::TrapFrame;
use crate::upcall::{self, Fault};

/// The addresses a program can have: its pointers are 32 bits.
pub const SPAN: usize = 1 << 32;

static LOADED: AtomicBool = AtomicBool::new(false);
/// Table slots of the program's entry and of the bridge's functions.
static ENTRY: AtomicUsize = AtomicUsize::new(0);
/// The program's code is what runs, not the kernel's.
static INSIDE: AtomicBool = AtomicBool::new(false);
static CALLS: AtomicU32 = AtomicU32::new(0);

type Start = extern "C" fn();
/// (to, from, bytes) -> 0, or 1 when the program's side is out of bounds.
type Copy = extern "C" fn(usize, usize, usize) -> u32;
/// (address, result) -> 0 or 1
type Load = extern "C" fn(usize, usize) -> u32;
/// (address, expected and result, new) -> 0 or 1
type Swap = extern "C" fn(usize, usize, u32) -> u32;

/// The function in slot `ENTRY + n` of the table.
///
/// # Safety
/// The host has filled the slot with a function of type `F`.
unsafe fn slot<F: core::marker::Copy>(n: usize) -> F {
    let index = ENTRY.load(Ordering::Relaxed) + n;
    // SAFETY: a function pointer is an index of the table; the engine
    // checks the type of the function at the call.
    unsafe { core::mem::transmute_copy(&index) }
}

/// Why the host did not take a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rejected;

/// Starts handing the host a module of `len` bytes.
pub fn begin(len: usize) {
    host::jk_host_program_begin(len);
}

/// Hands it the next bytes.
pub fn push(bytes: &[u8]) {
    host::jk_host_program_push(bytes.as_ptr() as usize, bytes.len());
}

/// Has the host compile the module and link it with the kernel.
pub fn load() -> Result<(), Rejected> {
    match host::jk_host_program_load() {
        0 => Err(Rejected),
        entry => {
            ENTRY.store(entry, Ordering::Relaxed);
            LOADED.store(true, Ordering::Relaxed);
            Ok(())
        }
    }
}

/// Runs the program on the calling thread, until its entry returns.
/// Interrupts are on.
pub fn run() {
    INSIDE.store(true, Ordering::Relaxed);
    // SAFETY: `load` succeeded: the slot holds the program's `_start`.
    unsafe { slot::<Start>(0)() };
    INSIDE.store(false, Ordering::Relaxed);
}

/// Whether the `len` bytes at `va` are the program's to give.
pub(super) fn owns(va: usize, len: usize) -> bool {
    LOADED.load(Ordering::Relaxed) && va < SPAN && len <= SPAN
}

/// # Safety
/// `dst` is valid for `len` bytes and `owns(src, len)`.
pub(super) unsafe fn copy_in(dst: *mut u8, src: usize, len: usize) -> usize {
    // SAFETY: the bridge checks the program's side, the caller the other.
    unsafe { slot::<Copy>(1)(dst as usize, src, len) as usize }
}

/// # Safety
/// `src` is valid for `len` bytes and `owns(dst, len)`.
pub(super) unsafe fn copy_out(dst: usize, src: *const u8, len: usize) -> usize {
    // SAFETY: as in `copy_in`.
    unsafe { slot::<Copy>(2)(dst, src as usize, len) as usize }
}

pub(super) fn load32(va: usize, out: &mut u32) -> usize {
    // SAFETY: the bridge writes one word at `out`.
    unsafe { slot::<Load>(3)(va, &raw mut *out as usize) as usize }
}

pub(super) fn cas32(va: usize, expected: &mut u32, new: u32) -> usize {
    // SAFETY: the bridge reads and writes one word at `expected`.
    unsafe { slot::<Swap>(4)(va, &raw mut *expected as usize, new) as usize }
}

/// A call of the program: the kernel's work, and what an interrupt would
/// have done meanwhile. Looking at the clock costs more than a short
/// call, so that happens once in a number of them.
fn call(number: usize, args: &[u64]) -> i64 {
    INSIDE.store(false, Ordering::Relaxed);
    let result = upcall::jk_program_call(number, args);
    if LOOK.swap(false, Ordering::Relaxed) || CALLS.fetch_add(1, Ordering::Relaxed) & 0x3f == 0x3f {
        take_interrupts(0);
        breathe();
        upcall::jk_program_return();
    }
    INSIDE.store(true, Ordering::Relaxed);
    result
}

/// The functions of `wasi_snapshot_preview1`, each a number the kernel
/// knows. The types are the interface's.
macro_rules! wasi {
    ($($number:literal $name:ident($($arg:ident: $ty:ty),*);)*) => {
        $(
            #[unsafe(no_mangle)]
            extern "C" fn $name($($arg: $ty),*) -> i32 {
                call($number, &[$(u64::from($arg)),*]) as i32
            }
        )*
    };
}

wasi! {
    0 jk_wasi_args_get(argv: u32, buf: u32);
    1 jk_wasi_args_sizes_get(count: u32, size: u32);
    2 jk_wasi_environ_get(env: u32, buf: u32);
    3 jk_wasi_environ_sizes_get(count: u32, size: u32);
    4 jk_wasi_clock_res_get(id: u32, out: u32);
    5 jk_wasi_clock_time_get(id: u32, precision: u64, out: u32);
    6 jk_wasi_fd_advise(fd: u32, offset: u64, len: u64, advice: u32);
    7 jk_wasi_fd_allocate(fd: u32, offset: u64, len: u64);
    8 jk_wasi_fd_close(fd: u32);
    9 jk_wasi_fd_datasync(fd: u32);
    10 jk_wasi_fd_fdstat_get(fd: u32, out: u32);
    11 jk_wasi_fd_fdstat_set_flags(fd: u32, flags: u32);
    12 jk_wasi_fd_fdstat_set_rights(fd: u32, base: u64, inheriting: u64);
    13 jk_wasi_fd_filestat_get(fd: u32, out: u32);
    14 jk_wasi_fd_filestat_set_size(fd: u32, size: u64);
    15 jk_wasi_fd_filestat_set_times(fd: u32, atim: u64, mtim: u64, flags: u32);
    16 jk_wasi_fd_pread(fd: u32, iovs: u32, count: u32, offset: u64, out: u32);
    17 jk_wasi_fd_prestat_get(fd: u32, out: u32);
    18 jk_wasi_fd_prestat_dir_name(fd: u32, path: u32, len: u32);
    19 jk_wasi_fd_pwrite(fd: u32, iovs: u32, count: u32, offset: u64, out: u32);
    20 jk_wasi_fd_read(fd: u32, iovs: u32, count: u32, out: u32);
    21 jk_wasi_fd_readdir(fd: u32, buf: u32, len: u32, cookie: u64, out: u32);
    22 jk_wasi_fd_renumber(fd: u32, to: u32);
    23 jk_wasi_fd_seek(fd: u32, offset: u64, whence: u32, out: u32);
    24 jk_wasi_fd_sync(fd: u32);
    25 jk_wasi_fd_tell(fd: u32, out: u32);
    26 jk_wasi_fd_write(fd: u32, iovs: u32, count: u32, out: u32);
    27 jk_wasi_path_create_directory(fd: u32, path: u32, len: u32);
    28 jk_wasi_path_filestat_get(fd: u32, flags: u32, path: u32, len: u32, out: u32);
    29 jk_wasi_path_filestat_set_times(fd: u32, flags: u32, path: u32, len: u32, atim: u64, mtim: u64, what: u32);
    30 jk_wasi_path_link(fd: u32, flags: u32, path: u32, len: u32, to_fd: u32, to: u32, to_len: u32);
    31 jk_wasi_path_open(fd: u32, dirflags: u32, path: u32, len: u32, oflags: u32, base: u64, inheriting: u64, flags: u32, out: u32);
    32 jk_wasi_path_readlink(fd: u32, path: u32, len: u32, buf: u32, buf_len: u32, out: u32);
    33 jk_wasi_path_remove_directory(fd: u32, path: u32, len: u32);
    34 jk_wasi_path_rename(fd: u32, path: u32, len: u32, to_fd: u32, to: u32, to_len: u32);
    35 jk_wasi_path_symlink(target: u32, target_len: u32, fd: u32, path: u32, len: u32);
    36 jk_wasi_path_unlink_file(fd: u32, path: u32, len: u32);
    37 jk_wasi_poll_oneoff(subscriptions: u32, events: u32, count: u32, out: u32);
    38 jk_wasi_proc_raise(signal: u32);
    39 jk_wasi_random_get(buf: u32, len: u32);
    40 jk_wasi_sched_yield();
    41 jk_wasi_sock_accept(fd: u32, flags: u32, out: u32);
    42 jk_wasi_sock_recv(fd: u32, iovs: u32, count: u32, flags: u32, out: u32, out_flags: u32);
    43 jk_wasi_sock_send(fd: u32, iovs: u32, count: u32, flags: u32, out: u32);
    44 jk_wasi_sock_shutdown(fd: u32, how: u32);
}

#[unsafe(no_mangle)]
extern "C" fn jk_wasi_proc_exit(code: u32) {
    call(45, &[u64::from(code)]);
}

/// `jerboa.syscall`: a Linux system call by its ARM64 number, for what
/// WASI has no function for (sockets, above all). Pointers are the
/// program's; structures have the 64-bit layout.
#[unsafe(no_mangle)]
extern "C" fn jk_program_syscall(
    number: u32,
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    e: u64,
    f: u64,
) -> i64 {
    call(46, &[u64::from(number), a, b, c, d, e, f])
}

/// The frame of a program that has none, for what the kernel says of it.
struct Nowhere(UnsafeCell<Option<TrapFrame>>);
// SAFETY: one thread of execution.
unsafe impl Sync for Nowhere {}
static NOWHERE: Nowhere = Nowhere(UnsafeCell::new(None));

/// The program did what the engine does not allow, and its stack is gone:
/// the host calls this on a new one, which is from now on the thread's.
/// `kind`: 0 an access out of bounds or a stack overflow, 1 arithmetic,
/// anything else an instruction that cannot run. Returns only if the
/// kernel was running, and then the machine is broken.
#[unsafe(no_mangle)]
extern "C" fn jk_wasm_program_trapped(kind: u32) {
    if !INSIDE.swap(false, Ordering::Relaxed) {
        return;
    }
    let fault = match kind {
        0 => Fault::Protection,
        1 => Fault::Arithmetic,
        _ => Fault::IllegalInstruction,
    };
    // SAFETY: only this function touches it, once.
    let frame = unsafe { (*NOWHERE.0.get()).insert(TrapFrame::new_user(0, 0)) };
    loop {
        upcall::jk_user_fault(frame, fault);
        upcall::jk_program_return();
    }
}
