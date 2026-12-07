//! Benchmarks of files: what a program that stores data does all day.
//!
//! Each line is one workload and one number. The program works in the
//! directory given as its first argument (default `/work`), needs about
//! 500 MiB there, and removes what it made. The second argument scales
//! the sizes in percent (default 100). With a third, whatever it is,
//! only the first workload runs.
//!
//! Not a test: the suite does not run it. It uses nothing but the
//! standard library, so the same binary runs on any kernel that runs
//! Linux programs, which is the point: `docs/benchmarks/b3-storage.md`.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

unsafe extern "C" {
    fn sync();
}

const MIB: usize = 1 << 20;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn data(len: usize, seed: u64) -> Vec<u8> {
    let mut rng = Rng(seed | 1);
    (0..len).map(|_| rng.next() as u8).collect()
}

fn rate(name: &str, bytes: usize, start: Instant) {
    let secs = start.elapsed().as_secs_f64();
    println!(
        "{name}: {:.1} MiB/s ({:.3} s)",
        bytes as f64 / MIB as f64 / secs,
        secs
    );
}

fn each(name: &str, ops: usize, start: Instant) {
    let ns = start.elapsed().as_nanos() as f64 / ops as f64;
    if ns >= 10_000.0 {
        println!("{name}: {:.1} us/op ({:.0} op/s)", ns / 1000.0, 1e9 / ns);
    } else {
        println!("{name}: {:.0} ns/op ({:.0} op/s)", ns, 1e9 / ns);
    }
}

fn create(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .unwrap()
}

fn main() {
    let root = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| "/work".into()));
    let scale: usize = std::env::args().nth(2).map_or(100, |a| a.parse().unwrap());
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let sized = |n: usize| (n * scale / 100).max(1);
    println!("fbench: scale {scale}%");

    // A large file, a megabyte per call, durable at the end.
    let big = root.join("big");
    let big_mib = sized(384);
    let chunk = data(MIB, 1);
    let start = Instant::now();
    let mut f = create(&big);
    for _ in 0..big_mib {
        f.write_all(&chunk).unwrap();
    }
    f.sync_all().unwrap();
    rate(
        "sequential write, 1 MiB calls, fsync at the end",
        big_mib * MIB,
        start,
    );
    // With a third argument, that is all: one workload alone, for whoever
    // counts what the VMM did during it.
    if std::env::args().nth(3).is_some() {
        println!("fbench: done");
        return;
    }

    // The same in pages: the cost of a call matters.
    let small = root.join("small");
    let small_mib = sized(64);
    let page = data(4096, 2);
    let start = Instant::now();
    let mut s = create(&small);
    for _ in 0..small_mib * 256 {
        s.write_all(&page).unwrap();
    }
    s.sync_all().unwrap();
    rate(
        "sequential write, 4 KiB calls, fsync at the end",
        small_mib * MIB,
        start,
    );

    // The large file back: more than memory may hold of it.
    let mut buf = vec![0u8; MIB];
    let start = Instant::now();
    let mut sum = 0u64;
    for i in 0..big_mib {
        f.read_exact_at(&mut buf, (i * MIB) as u64).unwrap();
        sum = sum.wrapping_add(u64::from(buf[i % MIB]));
    }
    rate(
        "sequential read of the large file, 1 MiB calls",
        big_mib * MIB,
        start,
    );
    std::hint::black_box(sum);

    // A file that is in memory: read once to bring it, then timed over
    // enough passes that the clock's grain and one stray interrupt do
    // not decide the figure.
    let warm = sized(32).min(small_mib);
    const PASSES: usize = 16;
    let mut start = Instant::now();
    for round in 0..=PASSES {
        if round == 1 {
            start = Instant::now();
        }
        for i in 0..warm {
            s.read_exact_at(&mut buf, (i * MIB) as u64).unwrap();
        }
    }
    rate(
        "read of a file in memory, 1 MiB calls",
        PASSES * warm * MIB,
        start,
    );

    // Pages read from all over a file in memory.
    let pages = small_mib * 256;
    let mut rng = Rng(3);
    let mut one = [0u8; 4096];
    let ops = sized(200_000);
    let start = Instant::now();
    for _ in 0..ops {
        let at = (rng.next() as usize % pages) * 4096;
        s.read_exact_at(&mut one, at as u64).unwrap();
    }
    each("random read, 4 KiB, file in memory", ops, start);

    // Pages overwritten all over the file, durable at the end: what a
    // database does between two checkpoints.
    let ops = sized(16_384);
    let start = Instant::now();
    for _ in 0..ops {
        let at = (rng.next() as usize % pages) * 4096;
        s.write_all_at(&page, at as u64).unwrap();
    }
    s.sync_all().unwrap();
    each("random write, 4 KiB, fsync at the end", ops, start);

    // The same, each write durable before the next: a commit per write.
    let ops = sized(300);
    let start = Instant::now();
    for _ in 0..ops {
        let at = (rng.next() as usize % pages) * 4096;
        s.write_all_at(&page, at as u64).unwrap();
        s.sync_data().unwrap();
    }
    each("random write, 4 KiB, fdatasync each", ops, start);

    // A log: short appends, each durable.
    let log = root.join("log");
    let mut l = create(&log);
    let line = data(128, 4);
    let ops = sized(300);
    let start = Instant::now();
    for _ in 0..ops {
        l.write_all(&line).unwrap();
        l.sync_all().unwrap();
    }
    each("append 128 bytes, fsync each", ops, start);

    // Many small files: made, found, removed.
    let dir = root.join("many");
    fs::create_dir(&dir).unwrap();
    let files = sized(2000);
    let start = Instant::now();
    for i in 0..files {
        File::create(dir.join(format!("file-{i:05}")))
            .unwrap()
            .write_all(&page)
            .unwrap();
    }
    unsafe { sync() };
    each("create a 4 KiB file, sync at the end", files, start);
    let start = Instant::now();
    for i in 0..files {
        fs::metadata(dir.join(format!("file-{i:05}"))).unwrap();
    }
    each("stat a file", files, start);
    let start = Instant::now();
    for i in 0..files {
        std::hint::black_box(fs::read(dir.join(format!("file-{i:05}"))).unwrap());
    }
    each("open, read and close a 4 KiB file", files, start);
    let start = Instant::now();
    for i in 0..files {
        fs::remove_file(dir.join(format!("file-{i:05}"))).unwrap();
    }
    unsafe { sync() };
    each("remove a file, sync at the end", files, start);

    drop((f, s, l));
    fs::remove_dir_all(&root).unwrap();
    println!("fbench: done");
}
