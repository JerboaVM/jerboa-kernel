//! A file in use beside a larger one that is not.
//!
//! `cached DIR BIG SMALL`: writes a file of BIG MiB and one of SMALL MiB,
//! makes both durable, and reads the small one whole several times.
//! Together they fit in memory with room to spare, so nothing has to
//! leave the cache: the kernel's last line says how many pages did, and
//! the test that runs this looks for none.
//!
//! What it caught: a cache that, holding more than half of memory, took
//! pages from the file being read on every call and read them back.

use std::fs::File;
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::Path;

const MIB: usize = 1 << 20;

fn fill(path: &Path, mib: usize, seed: u8) -> File {
    let chunk: Vec<u8> = (0..MIB).map(|n| (n % 253) as u8 ^ seed).collect();
    let mut f = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .unwrap();
    for _ in 0..mib {
        f.write_all(&chunk).unwrap();
    }
    f.sync_all().unwrap();
    f
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir = Path::new(&args[1]);
    let (big, small): (usize, usize) = (args[2].parse().unwrap(), args[3].parse().unwrap());
    std::fs::create_dir_all(dir).unwrap();
    let _big = fill(&dir.join("big"), big, 1);
    let f = fill(&dir.join("small"), small, 2);
    let mut buf = vec![0u8; MIB];
    for pass in 0..8 {
        for i in 0..small {
            f.read_exact_at(&mut buf, (i * MIB) as u64).unwrap();
            assert!(
                buf.iter()
                    .enumerate()
                    .all(|(n, b)| *b == (n % 253) as u8 ^ 2),
                "pass {pass}, MiB {i}"
            );
        }
    }
    println!("cached: ok");
}
