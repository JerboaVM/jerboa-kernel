//! Hello world as an ordinary program: the Rust standard library on a
//! statically linked musl. Starting it exercises what every real program
//! needs before `main`: thread-local storage, the heap, the auxiliary
//! vector, the environment and the signal set-up.

use std::collections::BTreeMap;

fn main() {
    println!("Hello from user mode (Rust std on musl)");
    for (i, arg) in std::env::args().enumerate() {
        println!("arg {i}: {arg}");
    }
    unsafe extern "C" {
        fn getuid() -> u32;
        fn getgid() -> u32;
    }
    // SAFETY: calls without arguments.
    let (uid, gid) = unsafe { (getuid(), getgid()) };
    println!("user {uid}:{gid}");
    match std::env::current_dir() {
        Ok(dir) => println!("cwd {}", dir.display()),
        Err(e) => println!("cwd unknown: {e}"),
    }
    let mut env: Vec<_> = std::env::vars().collect();
    env.sort();
    for (key, value) in env {
        println!("env {key}={value}");
    }

    // The heap, past what the first break gives: 16 MiB in one block and
    // many small allocations.
    let mut big = vec![0u8; 16 << 20];
    for (i, b) in big.iter_mut().enumerate().step_by(4096) {
        *b = (i >> 12) as u8;
    }
    let sum: u64 = big.iter().step_by(4096).map(|&b| u64::from(b)).sum();
    let mut map = BTreeMap::new();
    for i in 0..10_000u64 {
        map.insert(i, format!("value {i}"));
    }
    println!(
        "heap: {} pages touched, checksum {sum}, {} entries",
        big.len() / 4096,
        map.len()
    );

    // Floating point state must survive system calls.
    let x: f64 = (1..=100).map(f64::from).map(f64::sqrt).sum();
    println!("float: {x:.6}");
    eprintln!("std: ok");
    std::process::exit(std::env::args().count() as i32 - 1);
}
