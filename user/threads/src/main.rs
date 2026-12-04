//! Threads through Rust's standard library on musl: `clone`, futexes,
//! thread-local storage, timed waits and thread exit.
//!
//! Every check prints a line; the last line is `threads: ok`. A wrong
//! result ends the program with a message and a non-zero status.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Barrier, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

thread_local! {
    static LOCAL: std::cell::Cell<u64> = const { std::cell::Cell::new(7) };
}

fn check(what: &str, ok: bool) {
    if !ok {
        println!("FAIL: {what}");
        std::process::exit(1);
    }
    println!("ok: {what}");
}

fn main() {
    let cpus = thread::available_parallelism().map_or(0, |n| n.get());
    println!("threads: {cpus} CPUs available");
    check("the kernel reports its CPUs", cpus >= 1);

    // Many threads contending on one lock: a lost wake-up hangs here, a
    // broken lock loses counts.
    const THREADS: usize = 16;
    const ROUNDS: u64 = 20_000;
    let counter = Arc::new(Mutex::new(0u64));
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let counter = counter.clone();
            thread::spawn(move || {
                for _ in 0..ROUNDS {
                    *counter.lock().unwrap() += 1;
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    check(
        "a mutex under contention loses no update",
        *counter.lock().unwrap() == THREADS as u64 * ROUNDS,
    );

    // Thread-local storage: each thread sees its own copy, and floating
    // point survives being scheduled among the others.
    let handles: Vec<_> = (0..8u64)
        .map(|i| {
            thread::spawn(move || {
                LOCAL.with(|l| l.set(l.get() + i));
                let mut x = i as f64 + 0.5;
                for _ in 0..200 {
                    x = (x * 1.000001).sqrt().powi(2);
                    thread::yield_now();
                }
                (LOCAL.with(|l| l.get()), (x - (i as f64 + 0.5)).abs() < 0.01)
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    check(
        "thread-local storage is per thread",
        results.iter().enumerate().all(|(i, r)| r.0 == 7 + i as u64),
    );
    check(
        "floating point state is per thread",
        results.iter().all(|r| r.1),
    );
    check(
        "the main thread's copy is untouched",
        LOCAL.with(|l| l.get()) == 7,
    );

    // A condition variable: producers and consumers.
    let queue = Arc::new((
        Mutex::new(std::collections::VecDeque::<u64>::new()),
        Condvar::new(),
    ));
    let consumed = Arc::new(AtomicU64::new(0));
    let consumers: Vec<_> = (0..4)
        .map(|_| {
            let (queue, consumed) = (queue.clone(), consumed.clone());
            thread::spawn(move || {
                loop {
                    let (lock, ready) = &*queue;
                    let mut items = ready
                        .wait_while(lock.lock().unwrap(), |q| q.is_empty())
                        .unwrap();
                    let item = items.pop_front().unwrap();
                    drop(items);
                    if item == 0 {
                        return;
                    }
                    consumed.fetch_add(item, Ordering::Relaxed);
                }
            })
        })
        .collect();
    for item in 1..=1000u64 {
        queue.0.lock().unwrap().push_back(item);
        queue.1.notify_one();
    }
    for _ in 0..4 {
        queue.0.lock().unwrap().push_back(0);
        queue.1.notify_all();
    }
    for c in consumers {
        c.join().unwrap();
    }
    check(
        "a condition variable delivers every item once",
        consumed.load(Ordering::Relaxed) == 500_500,
    );

    // Channels and a barrier.
    let (tx, rx) = mpsc::channel();
    let barrier = Arc::new(Barrier::new(8));
    let started = Arc::new(AtomicUsize::new(0));
    for id in 0..8u64 {
        let (tx, barrier, started) = (tx.clone(), barrier.clone(), started.clone());
        thread::spawn(move || {
            started.fetch_add(1, Ordering::SeqCst);
            barrier.wait();
            for n in 0..100 {
                tx.send(id * 1000 + n).unwrap();
            }
        });
    }
    drop(tx);
    let mut per_sender: HashMap<u64, Vec<u64>> = HashMap::new();
    for v in rx {
        per_sender.entry(v / 1000).or_default().push(v % 1000);
    }
    check(
        "a barrier releases all eight threads",
        started.load(Ordering::SeqCst) == 8,
    );
    check(
        "a channel keeps each sender's order",
        per_sender.len() == 8 && per_sender.values().all(|v| v.iter().copied().eq(0..100)),
    );

    // Readers and writers.
    let shared = Arc::new(RwLock::new(0u64));
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let shared = shared.clone();
            thread::spawn(move || {
                for _ in 0..2000 {
                    if i % 4 == 0 {
                        *shared.write().unwrap() += 1;
                    } else {
                        let _ = *shared.read().unwrap();
                    }
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    check(
        "a read-write lock loses no write",
        *shared.read().unwrap() == 4000,
    );

    // Timed waits.
    let start = Instant::now();
    thread::sleep(Duration::from_millis(50));
    let slept = start.elapsed();
    check(
        "sleep lasts at least what was asked",
        slept >= Duration::from_millis(50),
    );
    check(
        "sleep does not overshoot by much",
        slept < Duration::from_millis(500),
    );

    let pair = (Mutex::new(()), Condvar::new());
    let start = Instant::now();
    let (_guard, timeout) = pair
        .1
        .wait_timeout(pair.0.lock().unwrap(), Duration::from_millis(30))
        .unwrap();
    check(
        "a timed wait times out",
        timeout.timed_out() && start.elapsed() >= Duration::from_millis(30),
    );

    // Park and unpark across threads.
    let parked = thread::spawn(|| {
        thread::park();
        42
    });
    thread::sleep(Duration::from_millis(10));
    parked.thread().unpark();
    check("unpark wakes a parked thread", parked.join().unwrap() == 42);

    // Many short-lived threads: stacks and identifiers are given back.
    for round in 0..50 {
        let handles: Vec<_> = (0..8)
            .map(|i| thread::spawn(move || round * 8 + i))
            .collect();
        let sum: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
        if sum != (0..8).map(|i| round * 8 + i).sum() {
            check("short-lived threads return their values", false);
        }
    }
    check("400 short-lived threads come and go", true);

    println!("threads: ok");
}
