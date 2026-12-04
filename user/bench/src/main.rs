//! Micro-benchmarks of the kernel paths every program uses: entering the
//! kernel, reading the clock, switching threads, faulting pages in,
//! starting threads. Each prints nanoseconds per operation, the median of
//! several rounds, so that two kernels or two builds can be compared.
//!
//! Not a test: the suite does not run it. Run it with a release kernel on
//! a quiet machine, `cargo xtask run --release bench`.

use std::ffi::c_void;
use std::time::Instant;

#[cfg(target_arch = "x86_64")]
const SYS_GETPPID: i64 = 110;
#[cfg(target_arch = "aarch64")]
const SYS_GETPPID: i64 = 173;

#[repr(C)]
#[derive(Default)]
struct TimeSpec {
    sec: i64,
    nsec: i64,
}

unsafe extern "C" {
    fn syscall(nr: i64, ...) -> i64;
    fn clock_gettime(clock: i32, ts: *mut TimeSpec) -> i32;
    fn pipe(fds: *mut i32) -> i32;
    fn read(fd: i32, buf: *mut c_void, len: usize) -> isize;
    fn write(fd: i32, buf: *const c_void, len: usize) -> isize;
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64)
    -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
}

/// Runs `round` several times and prints the median time per operation.
fn bench(name: &str, ops: u64, mut round: impl FnMut(u64)) {
    const ROUNDS: usize = 7;
    round(ops / 10 + 1); // warm up
    let mut times: Vec<f64> = (0..ROUNDS)
        .map(|_| {
            let started = Instant::now();
            round(ops);
            started.elapsed().as_nanos() as f64 / ops as f64
        })
        .collect();
    times.sort_by(|a, b| a.total_cmp(b));
    println!(
        "bench: {name:28} {:10.1} ns/op  (min {:.1}, max {:.1})",
        times[ROUNDS / 2],
        times[0],
        times[ROUNDS - 1]
    );
}

fn pipe_pair() -> (i32, i32) {
    let mut fds = [0i32; 2];
    assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
    (fds[0], fds[1])
}

fn main() {
    println!(
        "bench: {} CPUs",
        std::thread::available_parallelism().map_or(0, |n| n.get())
    );

    bench("system call (getppid)", 1_000_000, |n| {
        for _ in 0..n {
            unsafe { syscall(SYS_GETPPID) };
        }
    });

    bench("clock_gettime (vDSO)", 1_000_000, |n| {
        let mut ts = TimeSpec::default();
        for _ in 0..n {
            unsafe { clock_gettime(1, &mut ts) };
        }
        std::hint::black_box(&ts);
    });

    // A byte to another thread and one back: two blocking reads, two
    // wake-ups, and the switches between them.
    let (to_peer_r, to_peer_w) = pipe_pair();
    let (from_peer_r, from_peer_w) = pipe_pair();
    let peer = std::thread::spawn(move || {
        let mut b = 0u8;
        while unsafe { read(to_peer_r, (&mut b as *mut u8).cast(), 1) } == 1 && b != 0 {
            unsafe { write(from_peer_w, (&b as *const u8).cast(), 1) };
        }
    });
    bench("pipe round trip, 2 threads", 100_000, |n| {
        let mut b = 1u8;
        for _ in 0..n {
            unsafe { write(to_peer_w, (&b as *const u8).cast(), 1) };
            unsafe { read(from_peer_r, (&mut b as *mut u8).cast(), 1) };
        }
    });
    unsafe { write(to_peer_w, [0u8].as_ptr().cast(), 1) };
    peer.join().unwrap();

    bench("pipe write + read, 4 KiB", 200_000, |n| {
        let (r, w) = (from_peer_r, from_peer_w);
        let mut buf = [7u8; 4096];
        for _ in 0..n {
            unsafe { write(w, buf.as_ptr().cast(), 4096) };
            unsafe { read(r, buf.as_mut_ptr().cast(), 4096) };
        }
    });

    bench("mmap + touch + munmap, 1 page", 200_000, |n| {
        for _ in 0..n {
            let p = unsafe { mmap(std::ptr::null_mut(), 4096, 3, 0x22, -1, 0) } as *mut u8;
            unsafe { p.write_volatile(1) };
            unsafe { munmap(p.cast(), 4096) };
        }
    });

    bench("page fault, 256 pages mapped", 20, |n| {
        for _ in 0..n {
            let len = 256 * 4096;
            let p = unsafe { mmap(std::ptr::null_mut(), len, 3, 0x22, -1, 0) } as *mut u8;
            for page in 0..256 {
                unsafe { p.add(page * 4096).write_volatile(1) };
            }
            unsafe { munmap(p.cast(), len) };
        }
    });

    bench("thread create + join", 5_000, |n| {
        for _ in 0..n {
            std::thread::spawn(|| {}).join().unwrap();
        }
    });

    let lock = std::sync::Arc::new(std::sync::Mutex::new(0u64));
    bench("mutex, 4 threads contending", 400_000, |n| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let lock = lock.clone();
                std::thread::spawn(move || {
                    for _ in 0..n / 4 {
                        *lock.lock().unwrap() += 1;
                    }
                })
            })
            .collect();
        handles.into_iter().for_each(|h| h.join().unwrap());
    });
    println!("bench: done");
}
