//! Benchmarks of the network: what a program that serves or calls a
//! service does all day.
//!
//! `nbench serve PORT` is the far end: it does what each connection asks
//! for in its first byte, until one asks it to end. `nbench client ADDR
//! PORT [SCALE] [quit]` runs the workloads against it and prints a line
//! and a number for each; SCALE is a percentage of the sizes (default
//! 100), and `quit` ends the server afterwards.
//!
//! Not a test: the suite does not run it. It uses nothing but the
//! standard library, so the same binary runs on any kernel that runs
//! Linux programs, and on the host: `docs/benchmarks/b4-network.md`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

const MIB: usize = 1 << 20;
/// What a connection asks for.
const SINK: u8 = b'S';
const SOURCE: u8 = b'G';
const ANSWER: u8 = b'R';
const QUIT: u8 = b'Q';

fn serve_one(mut s: TcpStream) -> bool {
    let _ = s.set_nodelay(true);
    let mut head = [0u8; 9];
    if s.read_exact(&mut head).is_err() {
        return false;
    }
    let n = u64::from_le_bytes(head[1..].try_into().unwrap()) as usize;
    let mut buf = vec![0x5au8; 256 * 1024];
    match head[0] {
        // `n` bytes from the client, acknowledged when all are here. The
        // count comes first, so that nobody has to close half of the
        // connection to say it is done: not every kernel can.
        SINK => {
            let mut total = 0usize;
            while total < n {
                match s.read(&mut buf) {
                    Ok(got) if got > 0 => total += got,
                    _ => break,
                }
            }
            let _ = s.write_all(&(total as u64).to_le_bytes());
        }
        // `n` bytes for the client.
        SOURCE => {
            let mut left = n;
            while left > 0 {
                let step = left.min(buf.len());
                if s.write_all(&buf[..step]).is_err() {
                    break;
                }
                left -= step;
            }
        }
        // Messages of `n` bytes, each sent back, until the client closes.
        ANSWER => {
            let mut msg = vec![0u8; n.clamp(1, MIB)];
            while s.read_exact(&mut msg).is_ok() {
                if s.write_all(&msg).is_err() {
                    break;
                }
            }
        }
        QUIT => {
            let _ = s.write_all(b"bye");
            return true;
        }
        _ => {}
    }
    false
}

fn serve(port: u16) {
    let l = TcpListener::bind(("0.0.0.0", port)).expect("bind");
    println!("nbench: serving on {port}");
    for s in l.incoming() {
        let Ok(s) = s else { continue };
        let mut first = [0u8; 1];
        // The one that ends the service is answered here; the rest each
        // on a thread of its own.
        if s.peek(&mut first).is_ok_and(|n| n == 1) && first[0] == QUIT {
            serve_one(s);
            break;
        }
        thread::spawn(move || serve_one(s));
    }
    println!("nbench: done");
}

fn open(target: SocketAddr, what: u8, n: usize) -> TcpStream {
    let mut s = TcpStream::connect(target).expect("connect");
    s.set_nodelay(true).unwrap();
    let mut head = [0u8; 9];
    head[0] = what;
    head[1..].copy_from_slice(&(n as u64).to_le_bytes());
    s.write_all(&head).unwrap();
    s
}

fn rate(name: &str, bytes: usize, start: Instant) {
    let secs = start.elapsed().as_secs_f64();
    println!(
        "{name}: {:.1} MiB/s ({secs:.3} s)",
        bytes as f64 / MIB as f64 / secs
    );
}

fn each(name: &str, ops: usize, start: Instant) {
    let ns = start.elapsed().as_nanos() as f64 / ops as f64;
    if ns >= 10_000.0 {
        println!("{name}: {:.1} us/op ({:.0} op/s)", ns / 1000.0, 1e9 / ns);
    } else {
        println!("{name}: {ns:.0} ns/op ({:.0} op/s)", 1e9 / ns);
    }
}

/// Sends `total` bytes in calls of `call` and waits for the far end to
/// say it has them all.
fn send(target: SocketAddr, total: usize, call: usize) {
    let mut s = open(target, SINK, total);
    let buf = vec![0xa5u8; call];
    let mut left = total;
    while left > 0 {
        let step = left.min(call);
        s.write_all(&buf[..step]).unwrap();
        left -= step;
    }
    let mut count = [0u8; 8];
    s.read_exact(&mut count).unwrap();
    assert_eq!(
        u64::from_le_bytes(count),
        total as u64,
        "the far end counted the same"
    );
}

fn receive(target: SocketAddr, total: usize) {
    let mut s = open(target, SOURCE, total);
    let mut buf = vec![0u8; 256 * 1024];
    let mut got = 0;
    while got < total {
        let n = s.read(&mut buf).unwrap();
        assert!(n > 0, "the far end closed after {got} of {total} bytes");
        got += n;
    }
}

fn round_trips(target: SocketAddr, size: usize, ops: usize) {
    let mut s = open(target, ANSWER, size);
    let mut msg = vec![7u8; size];
    for _ in 0..ops {
        s.write_all(&msg).unwrap();
        s.read_exact(&mut msg).unwrap();
    }
}

fn client(addr: &str, port: u16, scale: usize, quit: bool) {
    let target: SocketAddr = format!("{addr}:{port}").parse().expect("ADDR PORT");
    // The far end may still be starting.
    let start = Instant::now();
    loop {
        match TcpStream::connect_timeout(&target, Duration::from_secs(5)) {
            Ok(s) => {
                // An answer of nothing, so the server's thread ends.
                drop(s);
                break;
            }
            Err(e) if start.elapsed() > Duration::from_secs(30) => panic!("connect: {e}"),
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
    let sized = |n: usize| (n * scale / 100).max(1);
    println!("nbench: scale {scale}%");

    // `NBENCH_ONLY=N` runs the Nth measurement alone, to look at one
    // with the kernel's counters.
    let only: Option<usize> = std::env::var("NBENCH_ONLY")
        .ok()
        .and_then(|v| v.parse().ok());

    let total = sized(1024) * MIB;
    if only.is_none_or(|n| n == 1) {
        let start = Instant::now();
        send(target, total, 64 * 1024);
        rate("send, one connection, 64 KiB calls", total, start);
    }

    if only.is_none_or(|n| n == 2) {
        let start = Instant::now();
        receive(target, total);
        rate("receive, one connection", total, start);
    }

    let small = sized(64) * MIB;
    if only.is_none_or(|n| n == 3) {
        let start = Instant::now();
        send(target, small, 1024);
        rate("send, one connection, 1 KiB calls", small, start);
    }

    let each_total = sized(512) * MIB;
    if only.is_none_or(|n| n == 4) {
        let start = Instant::now();
        let streams: Vec<_> = (0..4)
            .map(|_| thread::spawn(move || send(target, each_total, 64 * 1024)))
            .collect();
        for s in streams {
            s.join().unwrap();
        }
        rate(
            "send, four connections at once, 64 KiB calls",
            4 * each_total,
            start,
        );
    }

    if only.is_none_or(|n| n == 5) {
        let start = Instant::now();
        let streams: Vec<_> = (0..4)
            .map(|_| thread::spawn(move || receive(target, each_total)))
            .collect();
        for s in streams {
            s.join().unwrap();
        }
        rate("receive, four connections at once", 4 * each_total, start);
    }

    let ops = sized(20_000);
    if only.is_none_or(|n| n == 6) {
        let start = Instant::now();
        round_trips(target, 1, ops);
        each("round trip of one byte", ops, start);
    }

    if only.is_none_or(|n| n == 7) {
        let start = Instant::now();
        round_trips(target, 4096, ops);
        each("round trip of 4 KiB", ops, start);
    }

    let per = sized(5_000);
    if only.is_none_or(|n| n == 8) {
        let start = Instant::now();
        let callers: Vec<_> = (0..8)
            .map(|_| thread::spawn(move || round_trips(target, 128, per)))
            .collect();
        for c in callers {
            c.join().unwrap();
        }
        each(
            "round trip of 128 bytes, eight connections at once",
            8 * per,
            start,
        );
    }

    let conns = sized(2_000);
    if only.is_none_or(|n| n == 9) {
        let start = Instant::now();
        for _ in 0..conns {
            round_trips(target, 16, 1);
        }
        each("connect, one round trip and close", conns, start);
    }

    if quit {
        let mut s = open(target, QUIT, 0);
        let mut bye = Vec::new();
        s.read_to_end(&mut bye).unwrap();
        assert_eq!(bye, b"bye");
    }
    println!("nbench: done");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("serve") => serve(args[2].parse().expect("PORT")),
        Some("client") => {
            let scale = args.get(4).and_then(|a| a.parse().ok()).unwrap_or(100);
            let quit = args.iter().skip(4).any(|a| a == "quit");
            client(&args[2], args[3].parse().expect("PORT"), scale, quit);
        }
        _ => {
            eprintln!("usage: nbench serve PORT | nbench client ADDR PORT [SCALE] [quit]");
            std::process::exit(2);
        }
    }
}
