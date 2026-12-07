//! Files under load: the page cache's test.
//!
//! A few files are written at random places, cut, grown, renamed, removed
//! and read back, thousands of times, next to a copy of what each must
//! hold. Then a file larger than the memory the kernel may keep it in is
//! written and read back, so its pages go to the disk and return. Last,
//! one file is written, cut and read by one thread while two others ask
//! for it to be made durable, over and over: its pages travel to the disk
//! while they change.
//!
//! Every check prints a line; the last is `churn: ok`. The program works
//! in the directory given as its first argument (default `/work`) and
//! leaves there the files and `manifest`, a line per file with its size
//! and a hash, for whoever looks at the disk afterwards. The second
//! argument is the size of the large file in MiB (default 160). Nothing
//! is synced at the end on purpose: an orderly shutdown must be enough.
//! It passes on Linux as it is.

use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

unsafe extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64)
    -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
    fn pwrite(fd: i32, buf: *const c_void, len: usize, off: i64) -> isize;
}

fn check(what: &str, ok: bool) {
    if ok {
        println!("ok: {what}");
    } else {
        println!("FAIL: {what}");
        std::process::exit(1);
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

/// FNV-1a, 64 bits: what the host computes too.
fn hash(data: &[u8], mut h: u64) -> u64 {
    for b in data {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

const FNV: u64 = 0xcbf2_9ce4_8422_2325;
const FILES: usize = 6;
/// No file of the first part grows past this.
const LIMIT: usize = 3 << 20;

struct Twin {
    path: PathBuf,
    file: File,
    model: Vec<u8>,
}

fn open(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .unwrap()
}

fn agree(twin: &Twin, step: usize) {
    let on_disk = fs::read(&twin.path).unwrap();
    if on_disk != twin.model {
        let at = on_disk
            .iter()
            .zip(&twin.model)
            .position(|(a, b)| a != b)
            .unwrap_or(on_disk.len().min(twin.model.len()));
        println!(
            "FAIL: step {step}: {} has {} bytes, expected {}; they differ at {at}",
            twin.path.display(),
            on_disk.len(),
            twin.model.len()
        );
        std::process::exit(1);
    }
}

fn churn(root: &Path, steps: usize) -> Vec<Twin> {
    let mut rng = Rng(0x5eed_cafe_f00d_0001);
    let mut twins: Vec<Twin> = (0..FILES)
        .map(|i| {
            let path = root.join(format!("f{i}"));
            Twin {
                file: open(&path),
                path,
                model: Vec::new(),
            }
        })
        .collect();
    let mut renames = 0;
    for step in 0..steps {
        let which = rng.below(FILES);
        let twin = &mut twins[which];
        let len = twin.model.len();
        match rng.below(100) {
            // A write anywhere: over data, across the end, past the end.
            0..55 => {
                let offset = match rng.below(4) {
                    0 => len,
                    1 => len + rng.below(40_000),
                    _ => rng.below(len + 1),
                };
                let size = match rng.below(6) {
                    0 => 1 + rng.below(16),
                    1 => 4096 * (1 + rng.below(8)),
                    2 => 1 + rng.below(300_000),
                    _ => 1 + rng.below(9000),
                };
                if offset + size > LIMIT {
                    continue;
                }
                let data = rng.bytes(size);
                twin.file.write_all_at(&data, offset as u64).unwrap();
                if twin.model.len() < offset + size {
                    twin.model.resize(offset + size, 0);
                }
                twin.model[offset..offset + size].copy_from_slice(&data);
            }
            // A read of a random piece.
            55..75 => {
                let offset = rng.below(len + 1);
                let size = rng.below(70_000);
                let mut buf = vec![0xa5u8; size];
                let got = twin.file.read_at(&mut buf, offset as u64).unwrap();
                let expect = &twin.model[offset..(offset + size).min(len)];
                if got != expect.len() || buf[..got] != *expect {
                    println!(
                        "FAIL: step {step}: reading {size} bytes at {offset} of {} gave {got} bytes that are not the file's",
                        twin.path.display()
                    );
                    std::process::exit(1);
                }
            }
            // Shorter, or longer with zeros.
            75..85 => {
                let size = if rng.below(3) == 0 {
                    (len + rng.below(50_000)).min(LIMIT)
                } else {
                    rng.below(len + 1)
                };
                twin.file.set_len(size as u64).unwrap();
                twin.model.resize(size, 0);
            }
            85..90 => twin.file.sync_all().unwrap(),
            // Closed and opened again: the cache must still be the file.
            90..94 => {
                twin.file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&twin.path)
                    .unwrap();
            }
            // Removed while open, and a new file under the name.
            94..97 => {
                fs::remove_file(&twin.path).unwrap();
                let mut tail = vec![0u8; len.min(100)];
                let at = len - tail.len();
                twin.file.read_exact_at(&mut tail, at as u64).unwrap();
                if tail != twin.model[at..] {
                    println!("FAIL: step {step}: a removed file lost its contents while open");
                    std::process::exit(1);
                }
                twin.file = open(&twin.path);
                twin.model.clear();
            }
            // A new name; the open file follows.
            _ => {
                renames += 1;
                let path = root.join(format!("f{which}-{renames}"));
                fs::rename(&twin.path, &path).unwrap();
                twin.path = path;
            }
        }
        if step % 500 == 499 {
            for twin in &twins {
                agree(twin, step);
            }
        }
    }
    for twin in &twins {
        agree(twin, steps);
        let meta = fs::metadata(&twin.path).unwrap();
        assert_eq!(meta.len() as usize, twin.model.len());
    }
    twins
}

/// A write whose buffer ends before its length does: what arrived is in
/// the file, the count says how much, and nothing else changed.
fn short_write(root: &Path) {
    const PAGE: usize = 4096;
    let map = unsafe { mmap(std::ptr::null_mut(), 2 * PAGE, 3, 0x22, -1, 0) };
    assert!(!map.is_null() && map as isize != -1);
    assert_eq!(
        unsafe { munmap(map.cast::<u8>().add(PAGE).cast(), PAGE) },
        0
    );
    let buf = unsafe { std::slice::from_raw_parts_mut(map.cast::<u8>(), PAGE) };
    for (i, b) in buf.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    // Into an existing file, over its data and past its end.
    let path = root.join("short");
    let before: Vec<u8> = (0..10_000).map(|i| (i % 7) as u8).collect();
    fs::write(&path, &before).unwrap();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let from = unsafe { map.cast::<u8>().add(PAGE - 100) };
    let n = unsafe { pwrite(file.as_raw_fd(), from.cast(), 300, 9_950) };
    check(
        "a write from a buffer that ends early is short",
        n > 0 && n <= 100,
    );
    let n = n as usize;
    let mut expect = before.clone();
    expect.resize(expect.len().max(9_950 + n), 0);
    expect[9_950..9_950 + n].copy_from_slice(&buf[PAGE - 100..PAGE - 100 + n]);
    check(
        "and the file holds exactly what arrived",
        fs::read(&path).unwrap() == expect,
    );
    // Into pages the file does not have yet.
    let n = unsafe { pwrite(file.as_raw_fd(), from.cast(), 5000, 40_000) };
    check("also where the file had nothing", n > 0 && n <= 100);
    let got = fs::read(&path).unwrap();
    check(
        "and the file ends where the data did",
        got.len() == 40_000 + n as usize
            && got[expect.len()..40_000].iter().all(|b| *b == 0)
            && got[40_000..] == buf[PAGE - 100..PAGE - 100 + n as usize],
    );
    let nothing = unsafe { pwrite(file.as_raw_fd(), map.cast::<u8>().add(PAGE).cast(), 10, 0) };
    check("a buffer that is not there writes nothing", nothing == -1);
    check(
        "and leaves the file as it was",
        fs::read(&path).unwrap() == got,
    );
    fs::remove_file(&path).unwrap();
    unsafe { munmap(map, PAGE) };
}

/// The eight bytes at `offset` (a multiple of eight) of the large file.
fn word(offset: u64) -> u64 {
    (offset ^ 0x9e37_79b9_7f4a_7c15).wrapping_mul(0xff51_afd7_ed55_8ccd)
}

fn fill(buf: &mut [u8], offset: u64) {
    #[allow(
        clippy::chunks_exact_to_as_chunks,
        reason = "as in the kernel's workspace"
    )]
    for (i, chunk) in buf.chunks_exact_mut(8).enumerate() {
        chunk.copy_from_slice(&word(offset + 8 * i as u64).to_le_bytes());
    }
}

fn large(root: &Path, mib: usize) -> (PathBuf, u64, u64) {
    const CHUNK: usize = 1 << 20;
    let path = root.join("large");
    let mut file = open(&path);
    let mut buf = vec![0u8; CHUNK];
    let mut sum = FNV;
    for i in 0..mib {
        fill(&mut buf, (i * CHUNK) as u64);
        sum = hash(&buf, sum);
        file.write_all(&buf).unwrap();
    }
    let size = (mib * CHUNK) as u64;
    check(
        "a file larger than the cache takes its size",
        file.metadata().unwrap().len() == size,
    );
    let mut expect = vec![0u8; CHUNK];
    let mut same = true;
    for i in 0..mib {
        fill(&mut expect, (i * CHUNK) as u64);
        file.read_exact_at(&mut buf, (i * CHUNK) as u64).unwrap();
        same &= buf == expect;
    }
    check("and reads back as written, start to end", same);
    // Pieces from all over, most of them no longer in memory, and a few
    // changed in place among pages that are.
    let mut rng = Rng(77);
    let mut same = true;
    for _ in 0..300 {
        let at = (rng.below(size as usize / 8 - 2048) * 8) as u64;
        let mut piece = vec![0u8; 8 * (1 + rng.below(2000))];
        let mut expect = piece.clone();
        fill(&mut expect, at);
        file.read_exact_at(&mut piece, at).unwrap();
        same &= piece == expect;
    }
    check("and in pieces from anywhere", same);
    // A write that is to replace whole pages the kernel no longer has in
    // memory, from a buffer that ends early: the pages keep the file's
    // data, except for what did arrive.
    const PAGE: usize = 4096;
    let map = unsafe { mmap(std::ptr::null_mut(), 2 * PAGE, 3, 0x22, -1, 0) };
    assert!(!map.is_null() && map as isize != -1);
    assert_eq!(
        unsafe { munmap(map.cast::<u8>().add(PAGE).cast(), PAGE) },
        0
    );
    let tail = unsafe { std::slice::from_raw_parts_mut(map.cast::<u8>().add(PAGE - 100), 100) };
    tail.fill(0xee);
    let n = unsafe {
        pwrite(
            file.as_raw_fd(),
            tail.as_ptr().cast(),
            2 * PAGE,
            PAGE as i64,
        )
    };
    check(
        "a short write over pages read from nowhere is short or fails",
        n == -1 || (n > 0 && n <= 100),
    );
    let n = n.max(0) as usize;
    let mut expect = vec![0u8; 4 * PAGE];
    fill(&mut expect, 0);
    expect[PAGE..PAGE + n].fill(0xee);
    let mut got = vec![0u8; 4 * PAGE];
    file.read_exact_at(&mut got, 0).unwrap();
    check(
        "and the rest of those pages is still the file's",
        got == expect,
    );
    fill(&mut expect, 0);
    file.write_all_at(&expect[PAGE..2 * PAGE], PAGE as u64)
        .unwrap();
    drop(file);
    (path, size, sum)
}

/// One file under several threads: one changes it and reads it back
/// against a copy, two keep asking for it to be on the disk. A page is
/// then often on its way to the disk when it is written again, cut off,
/// or read, and what the file holds must never depend on that.
fn contended(root: &Path) -> (PathBuf, u64, u64) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const MAX: usize = 8 << 20;
    let path = root.join("contended");
    let file = Arc::new(open(&path));
    let stop = Arc::new(AtomicBool::new(false));
    let syncs = Arc::new(AtomicUsize::new(0));
    let threads: Vec<_> = (0..2)
        .map(|i| {
            let (file, stop, syncs) = (file.clone(), stop.clone(), syncs.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    if i == 0 {
                        file.sync_data().unwrap();
                    } else {
                        file.sync_all().unwrap();
                    }
                    syncs.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();

    let mut rng = Rng(0x0c0f_fee0_dead_beef);
    let mut model: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 3 * 4096];
    let mut good = true;
    // Until the file has been synced a few hundred times under the
    // changes, however long a sync takes on this machine.
    for step in 0..30_000 {
        if step >= 3000 && syncs.load(Ordering::Relaxed) >= 400 {
            break;
        }
        match rng.below(40) {
            0 => {
                let size = rng.below(MAX);
                file.set_len(size as u64).unwrap();
                model.resize(size, 0);
            }
            1..=9 if !model.is_empty() => {
                let at = rng.below(model.len());
                let len = (1 + rng.below(buf.len())).min(model.len() - at);
                file.read_exact_at(&mut buf[..len], at as u64).unwrap();
                if buf[..len] != model[at..at + len] {
                    println!("contended: step {step}: {len} bytes at {at} differ");
                    good = false;
                    break;
                }
            }
            _ => {
                let at = rng.below(MAX - buf.len());
                let len = 1 + rng.below(buf.len());
                let data = rng.bytes(len);
                file.write_all_at(&data, at as u64).unwrap();
                if model.len() < at + data.len() {
                    model.resize(at + data.len(), 0);
                }
                model[at..at + data.len()].copy_from_slice(&data);
            }
        }
    }
    stop.store(true, Ordering::Release);
    for thread in threads {
        thread.join().unwrap();
    }
    check(
        "a file changed while it is synced reads as it was written",
        good,
    );
    check(
        "and was synced many times meanwhile",
        syncs.load(Ordering::Relaxed) > 20,
    );
    let mut all = vec![0u8; model.len()];
    file.read_exact_at(&mut all, 0).unwrap();
    check(
        "and holds at the end what its copy holds",
        all == model && file.metadata().unwrap().len() == model.len() as u64,
    );
    (path, model.len() as u64, hash(&model, FNV))
}

fn main() {
    let root = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| "/work".into()));
    let mib: usize = std::env::args().nth(2).map_or(160, |a| a.parse().unwrap());
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let twins = churn(&root, 6000);
    check("six files hold what six thousand operations left", true);
    short_write(&root);
    let (path, size, sum) = large(&root, mib);
    let (shared, shared_size, shared_sum) = contended(&root);

    let mut manifest = String::new();
    for twin in &twins {
        let name = twin.path.file_name().unwrap().to_str().unwrap();
        manifest += &format!(
            "{name} {} {:016x}\n",
            twin.model.len(),
            hash(&twin.model, FNV)
        );
    }
    manifest += &format!(
        "{} {size} {sum:016x}\n",
        path.file_name().unwrap().to_str().unwrap()
    );
    manifest += &format!(
        "{} {shared_size} {shared_sum:016x}\n",
        shared.file_name().unwrap().to_str().unwrap()
    );
    let mut out = File::create(root.join("manifest")).unwrap();
    out.write_all(manifest.as_bytes()).unwrap();
    println!("churn: ok");
}
