//! Memory the page cache holds is memory a program can have.
//!
//! The program fills the cache with a file, then asks at once for more
//! memory than is left beside it: first with the file's pages clean, then
//! with as many of them dirty as the kernel allows. Arguments: a directory
//! to work in, the megabytes of the file and of the first request, which
//! together must be more than the VM has, and the megabytes of the
//! second, which must be more than the VM has beside its dirty pages. The last line is `pressure: ok`. It
//! passes on Linux as it is.
//!
//! A fourth argument asks for one more step, and is the megabytes it
//! leaves dirty: few enough that nothing has started to write them, and
//! then all the memory `sysinfo` said was free when the program started,
//! before the cache held anything, less two and a half megabytes: the
//! kernel keeps about one and a half more by then than at the start, so
//! with three megabytes dirty the request fits only if at least one of
//! them is written and given up for the request itself. It is not for Linux in a container, where `sysinfo`
//! speaks of the host.

use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;

unsafe extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64)
    -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
    fn sysinfo(info: *mut [u64; 14]) -> i32;
}

const PAGE: usize = 4096;

fn check(what: &str, ok: bool) {
    if ok {
        println!("ok: {what}");
    } else {
        println!("FAIL: {what}");
        std::process::exit(1);
    }
}

/// Maps `len` bytes of memory and writes to every page of it, as fast as
/// it goes. Whether every page then holds what was written.
fn take(len: usize) -> bool {
    // SAFETY: anonymous memory of this program's own, unmapped below.
    unsafe {
        let p = mmap(std::ptr::null_mut(), len, 3, 0x22, -1, 0).cast::<u8>();
        assert!(
            p as isize != -1,
            "mmap: {}",
            std::io::Error::last_os_error()
        );
        for at in (0..len).step_by(PAGE) {
            p.add(at).cast::<usize>().write_volatile(at);
        }
        let kept = (0..len)
            .step_by(PAGE)
            .all(|at| p.add(at).cast::<usize>().read_volatile() == at);
        munmap(p.cast(), len);
        kept
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let root = PathBuf::from(args.next().unwrap_or_else(|| "/work".into()));
    let mib: usize = args.next().and_then(|n| n.parse().ok()).unwrap_or(40);
    let more: usize = args.next().and_then(|n| n.parse().ok()).unwrap_or(mib);
    fs::create_dir_all(&root).unwrap();
    let path = root.join("ballast");
    let block: Vec<u8> = (0..1 << 20).map(|i| ((i * 31) >> 3) as u8).collect();
    // What is free with nothing in the cache: later it holds what is
    // left of files that are gone, and that counts as used.
    let mut info = [0u64; 14];
    // SAFETY: `struct sysinfo` is 112 bytes, and this is 112 bytes.
    assert_eq!(unsafe { sysinfo(&mut info) }, 0);
    let free = info[5] as usize * (info[13] as u32).max(1) as usize;

    // The file written, synced and read again: its pages are in the
    // cache and the disk has them all.
    let mut f = File::create(&path).unwrap();
    for _ in 0..mib {
        f.write_all(&block).unwrap();
    }
    f.sync_all().unwrap();
    drop(f);
    let mut back = vec![0u8; 1 << 20];
    let mut f = File::open(&path).unwrap();
    let mut same = true;
    for _ in 0..mib {
        f.read_exact(&mut back).unwrap();
        same &= back == block;
    }
    drop(back);
    check("the file comes back from the cache", same);
    check("memory the cache held clean", take(mib << 20));

    // Written again and not synced: the cache holds pages it cannot
    // just drop.
    let mut f = File::create(&path).unwrap();
    for _ in 0..mib {
        f.write_all(&block).unwrap();
    }
    check("memory the cache held dirty", take(more << 20));
    drop(f);
    let all = fs::read(&path).unwrap();
    check(
        "the file is whole after that",
        all.len() == mib << 20 && all.chunks(1 << 20).all(|piece| piece == block),
    );
    drop(all);
    fs::remove_file(&path).unwrap();

    if let Some(few) = args.next().and_then(|n| n.parse::<usize>().ok()) {
        let mut f = File::create(&path).unwrap();
        for _ in 0..few {
            f.write_all(&block).unwrap();
        }
        check(
            "memory that only writing the dirty pages gives",
            take(free - (5 << 19)),
        );
        drop(f);
        let all = fs::read(&path).unwrap();
        check(
            "and the file is whole after that",
            all.len() == few << 20 && all.chunks(1 << 20).all(|piece| piece == block),
        );
        fs::remove_file(&path).unwrap();
    }
    println!("pressure: ok");
}
