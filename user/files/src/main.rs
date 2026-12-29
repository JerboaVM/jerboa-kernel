//! Files and directories, through the standard library and so through the
//! system calls a real program uses.
//!
//! Every check prints a line; the last line is `files: ok`. The program
//! works in the directory given as its first argument (default `/work`)
//! and leaves `persist.txt` there for whoever looks at the disk afterwards.
//! It passes on Linux as it is.

use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const EINVAL: i32 = 22;
const ENOTDIR: i32 = 20;
const EISDIR: i32 = 21;
const ENAMETOOLONG: i32 = 36;
const ENOTEMPTY: i32 = 39;
const ELOOP: i32 = 40;

unsafe extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64)
    -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
    fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
    fn madvise(addr: *mut c_void, len: usize, advice: i32) -> i32;
    fn signal(sig: i32, handler: usize) -> usize;
    fn ftruncate(fd: i32, len: i64) -> i32;
    fn syscall(number: i64, ...) -> i64;
    fn msync(addr: *mut c_void, len: usize, flags: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn sync_file_range(fd: i32, offset: i64, len: i64, flags: u32) -> i32;
    fn mremap(addr: *mut c_void, old: usize, new: usize, flags: i32, ...) -> *mut c_void;
    fn sendfile(out_fd: i32, in_fd: i32, offset: *mut i64, count: usize) -> isize;
    fn inotify_init1(flags: i32) -> i32;
    fn inotify_add_watch(fd: i32, path: *const std::ffi::c_char, mask: u32) -> i32;
    fn inotify_rm_watch(fd: i32, wd: i32) -> i32;
    fn read(fd: i32, buf: *mut c_void, len: usize) -> isize;
    fn close(fd: i32) -> i32;
}

const EFAULT: i32 = 14;
const ETXTBSY: i32 = 26;
const SIGBUS: i32 = 7;

/// The file whose mapping reaches past its end, and how often that was
/// found out.
static SHORT_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
static BUS_ERRORS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Makes the file long enough for the access that failed, which then runs
/// again.
extern "C" fn on_bus(_: i32) {
    BUS_ERRORS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: a system call a signal handler may make.
    unsafe {
        ftruncate(
            SHORT_FD.load(std::sync::atomic::Ordering::SeqCst),
            4 * PAGE as i64,
        )
    };
}
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;
const MAP_PRIVATE: i32 = 2;
const MADV_DONTNEED: i32 = 4;
const EACCES: i32 = 13;
const MS_SYNC: i32 = 4;
const MAP_ANONYMOUS: i32 = 0x20;
const MAP_FIXED: i32 = 0x10;
const MREMAP_MAYMOVE: i32 = 1;
const PAGE: usize = 4096;

/// Maps `len` bytes of `f` from `offset`.
fn map(f: &File, len: usize, prot: i32, flags: i32, offset: usize) -> &'static mut [u8] {
    // SAFETY: a new mapping at an address the kernel chooses; it lives
    // until the program unmaps it or ends.
    unsafe {
        let p = mmap(
            std::ptr::null_mut(),
            len,
            prot,
            flags,
            std::os::fd::AsRawFd::as_raw_fd(f),
            offset as i64,
        );
        assert!(
            p as isize != -1,
            "mmap: {}",
            std::io::Error::last_os_error()
        );
        std::slice::from_raw_parts_mut(p.cast::<u8>(), len)
    }
}

fn check(what: &str, ok: bool) {
    if ok {
        println!("ok: {what}");
    } else {
        println!("FAIL: {what}");
        std::process::exit(1);
    }
}

fn pattern(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn os_error<T>(result: std::io::Result<T>) -> Option<i32> {
    result.err().and_then(|e| e.raw_os_error())
}

fn contents(root: &Path) {
    let path = root.join("a.txt");
    fs::write(&path, b"hello, disk\n").unwrap();
    check(
        "a file holds what was written",
        fs::read(&path).unwrap() == b"hello, disk\n",
    );
    check(
        "its size is the bytes written",
        fs::metadata(&path).unwrap().len() == 12,
    );

    let mut f = OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(b"more\n").unwrap();
    drop(f);
    check(
        "an append goes to the end",
        fs::read(&path).unwrap() == b"hello, disk\nmore\n",
    );

    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    f.seek(SeekFrom::Start(7)).unwrap();
    f.write_all(b"DISK").unwrap();
    check(
        "a seek reports the position",
        f.stream_position().unwrap() == 11,
    );
    check(
        "a seek from the end counts back",
        f.seek(SeekFrom::End(-5)).unwrap() == 12,
    );
    let mut rest = String::new();
    f.read_to_string(&mut rest).unwrap();
    check("a read continues from the position", rest == "more\n");
    let mut four = [0u8; 4];
    f.read_exact_at(&mut four, 7).unwrap();
    check(
        "a positioned read leaves the position alone",
        &four == b"DISK" && f.stream_position().unwrap() == 17,
    );
    f.write_all_at(b"!", 40).unwrap();
    let all = fs::read(&path).unwrap();
    check(
        "a write past the end leaves zeros between",
        all.len() == 41 && all[17..40].iter().all(|b| *b == 0) && all[40] == b'!',
    );

    f.set_len(5).unwrap();
    check("a file is cut", fs::read(&path).unwrap() == b"hello");
    f.set_len(5000).unwrap();
    let all = fs::read(&path).unwrap();
    check(
        "a file grown by its length reads zeros",
        all.len() == 5000 && all[5..].iter().all(|b| *b == 0),
    );
    check(
        "a read at the end returns nothing",
        f.read_at(&mut four, 5000).unwrap() == 0,
    );
}

fn big(root: &Path) {
    let path = root.join("big");
    let data = pattern(8 << 20 | 4321, 7);
    let mut f = File::create(&path).unwrap();
    // Writes of sizes that share no factor with a block.
    let mut at = 0;
    let mut size = 1;
    while at < data.len() {
        let n = size.min(data.len() - at);
        f.write_all(&data[at..at + n]).unwrap();
        at += n;
        size = size * 3 % 200_003 + 1;
    }
    f.sync_all().unwrap();
    drop(f);
    let mut back = Vec::new();
    let mut f = File::open(&path).unwrap();
    let mut buf = vec![0u8; 77_777];
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        back.extend_from_slice(&buf[..n]);
    }
    check("eight megabytes come back as written", back == data);

    // Overwrites in the middle, across block edges.
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let patch = pattern(10_000, 8);
    f.write_all_at(&patch, 4096 * 300 - 17).unwrap();
    let mut got = vec![0u8; 10_040];
    f.read_exact_at(&mut got, 4096 * 300 - 37).unwrap();
    check(
        "an overwrite in the middle changes only its bytes",
        got[..20] == data[4096 * 300 - 37..4096 * 300 - 17]
            && got[20..10_020] == patch[..]
            && got[10_020..] == data[4096 * 300 - 17 + 10_000..4096 * 300 - 17 + 10_020],
    );

    // A file with a hole.
    let sparse = root.join("sparse");
    let f = File::create(&sparse).unwrap();
    f.write_all_at(b"end", 3 << 20).unwrap();
    let meta = fs::metadata(&sparse).unwrap();
    check(
        "a hole takes no space",
        meta.len() == (3 << 20) + 3 && meta.blocks() < 64,
    );
    let all = fs::read(&sparse).unwrap();
    check(
        "a hole reads as zeros",
        all[..3 << 20].iter().all(|b| *b == 0) && &all[3 << 20..] == b"end",
    );

    // SAFETY: a private read-only mapping of a file this program wrote.
    unsafe {
        let f = File::open(&path).unwrap();
        let len = 64 * 1024;
        let map = mmap(
            std::ptr::null_mut(),
            len,
            1,
            2,
            std::os::fd::AsRawFd::as_raw_fd(&f),
            4096,
        );
        let ok = map as isize != -1
            && std::slice::from_raw_parts(map.cast::<u8>(), len) == &data[4096..4096 + len];
        check("a mapped file shows the file's bytes", ok);
        munmap(map, len);
    }
}

/// A file mapped in memory: pages that come from the file when they are
/// touched, and not before.
fn mapped(root: &Path) {
    let path = root.join("mapped");
    let len = 3 << 20;
    let data = pattern(len, 21);
    fs::write(&path, &data).unwrap();
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();

    // A private mapping that is written: the file must not change.
    let m = map(&f, len, PROT_READ | PROT_WRITE, MAP_PRIVATE, 0);
    check(
        "a mapping shows the file from end to end",
        m[..] == data[..],
    );
    m[5 * PAGE + 7] ^= 0xff;
    m[len - 1] ^= 0xff;
    let mut back = vec![0u8; len];
    f.read_exact_at(&mut back, 0).unwrap();
    check(
        "a write to a private mapping stays in the mapping",
        back == data
            && m[5 * PAGE + 7] == data[5 * PAGE + 7] ^ 0xff
            && m[len - 1] == data[len - 1] ^ 0xff,
    );
    // SAFETY: gives up the changed page of a mapping this program made.
    let gone = unsafe { madvise(m.as_mut_ptr().add(5 * PAGE).cast(), PAGE, MADV_DONTNEED) };
    check(
        "a private page given up comes back from the file",
        gone == 0 && m[5 * PAGE + 7] == data[5 * PAGE + 7],
    );
    // SAFETY: the mapping made above, not used again.
    unsafe { munmap(m.as_mut_ptr().cast(), len) };

    // The application's buffer is a mapping nobody has touched, of the
    // very file that is read: the kernel has to bring the page of the
    // buffer while it reads the file.
    let m = map(&f, len, PROT_READ | PROT_WRITE, MAP_PRIVATE, 0);
    let n = f
        .read_at(&mut m[PAGE..PAGE + 300_000], 2 * PAGE as u64 + 5)
        .unwrap();
    check(
        "a read into a mapping of the file read from",
        n == 300_000
            && m[PAGE..PAGE + n] == data[2 * PAGE + 5..2 * PAGE + 5 + n]
            && m[..PAGE] == data[..PAGE],
    );
    // SAFETY: as above.
    unsafe { munmap(m.as_mut_ptr().cast(), len) };

    // The other way: what is written is a mapping nobody has touched.
    let m = map(&f, len, PROT_READ, MAP_PRIVATE, 0);
    let copy = root.join("mapped-copy");
    let mut out = File::create(&copy).unwrap();
    out.write_all(&m[123..len - 456]).unwrap();
    drop(out);
    check(
        "a write from a mapping of a file",
        fs::read(&copy).unwrap() == data[123..len - 456],
    );
    // Onto itself, further on: source and target are the same pages.
    f.write_all_at(&m[..2 * PAGE + 100], PAGE as u64 + 50)
        .unwrap();
    f.read_exact_at(&mut back, 0).unwrap();
    // The bytes that overlap may be the old ones or the new ones; the
    // rest of the file is certain.
    check(
        "a write from a mapping onto the file it maps",
        back[..PAGE + 50] == data[..PAGE + 50] && back[3 * PAGE + 150..] == data[3 * PAGE + 150..],
    );
    let buf_err = {
        // A read-only mapping is not a buffer to read into.
        // SAFETY: the kernel refuses to write there; nothing is changed.
        let target =
            unsafe { std::slice::from_raw_parts_mut(m.as_ptr().add(64 * PAGE).cast_mut(), PAGE) };
        os_error(f.read_at(target, 0))
    };
    check(
        "a read into a read-only mapping is EFAULT",
        buf_err == Some(EFAULT),
    );
    // SAFETY: as above.
    unsafe { munmap(m.as_ptr().cast_mut().cast(), len) };
    fs::write(&path, &data).unwrap();

    // A shared mapping sees what is written to the file afterwards, in
    // pages it had read and in pages it had not.
    let m = map(&f, len, PROT_READ, MAP_SHARED, 0);
    let seen = m[0] == data[0] && m[2 * PAGE] == data[2 * PAGE];
    f.write_all_at(b"changed", 10).unwrap();
    f.write_all_at(&[0x5a; PAGE], 2 * PAGE as u64).unwrap();
    f.write_all_at(b"later", 9 * PAGE as u64 + 1).unwrap();
    check(
        "a shared mapping follows the file",
        seen && &m[10..17] == b"changed"
            && m[2 * PAGE..3 * PAGE].iter().all(|b| *b == 0x5a)
            && &m[9 * PAGE + 1..9 * PAGE + 6] == b"later"
            && m[9 * PAGE + 6..10 * PAGE] == data[9 * PAGE + 6..10 * PAGE],
    );
    // SAFETY: as above.
    unsafe { munmap(m.as_ptr().cast_mut().cast(), len) };
    fs::write(&path, &data).unwrap();

    // A mapping made read-only and opened for writing later.
    let m = map(&f, len, PROT_READ, MAP_PRIVATE, 0);
    let first = m[7 * PAGE];
    // SAFETY: changes the protection of a mapping this program made.
    let opened = unsafe { mprotect(m.as_mut_ptr().cast(), len, PROT_READ | PROT_WRITE) };
    m[7 * PAGE] = !first;
    m[8 * PAGE] = !data[8 * PAGE];
    f.read_exact_at(&mut back, 0).unwrap();
    check(
        "a private mapping opened for writing still spares the file",
        opened == 0 && back == data && m[7 * PAGE] == !first && m[8 * PAGE] == !data[8 * PAGE],
    );
    // SAFETY: as above.
    unsafe { munmap(m.as_mut_ptr().cast(), len) };

    // A mapping made longer goes on being the file, where it is if there
    // is room and somewhere else if there is not; a page the program
    // changed keeps the change.
    // SAFETY: mappings this program makes and gives up here.
    unsafe {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&f);
        let rw = PROT_READ | PROT_WRITE;
        // Memory right after the mapping, so that it cannot grow in place.
        let area = mmap(
            std::ptr::null_mut(),
            8 * PAGE,
            rw,
            MAP_PRIVATE | MAP_ANONYMOUS,
            -1,
            0,
        );
        let m = mmap(area, 4 * PAGE, rw, MAP_PRIVATE | MAP_FIXED, fd, PAGE as i64);
        assert!(area as isize != -1 && m == area);
        let bytes = m.cast::<u8>();
        *bytes.add(PAGE + 3) = !data[2 * PAGE + 3];
        let first = *bytes;
        let stay = mremap(m, 4 * PAGE, 64 * PAGE, 0);
        let moved = mremap(m, 4 * PAGE, 64 * PAGE, MREMAP_MAYMOVE);
        let ok =
            stay as isize == -1 && moved as isize != -1 && moved != m && first == data[PAGE] && {
                let all = std::slice::from_raw_parts(moved.cast::<u8>(), 64 * PAGE);
                all[PAGE + 3] == !data[2 * PAGE + 3]
                    && all[..PAGE + 3] == data[PAGE..2 * PAGE + 3]
                    && all[PAGE + 4..] == data[2 * PAGE + 4..65 * PAGE]
            };
        check("a mapping of a file moved and made longer", ok);
        // In place: nothing follows it where it went.
        let grown = mremap(moved, 64 * PAGE, 80 * PAGE, MREMAP_MAYMOVE);
        let ok = grown as isize != -1 && {
            let all = std::slice::from_raw_parts(grown.cast::<u8>(), 80 * PAGE);
            all[PAGE + 3] == !data[2 * PAGE + 3] && all[64 * PAGE..] == data[65 * PAGE..81 * PAGE]
        };
        // A page that was only read moved as the page cache's own: a
        // write to it now must still not reach the file.
        *grown.cast::<u8>() = !data[PAGE];
        let mut byte = [0u8; 1];
        f.read_exact_at(&mut byte, PAGE as u64).unwrap();
        let ok = ok && byte[0] == data[PAGE] && *grown.cast::<u8>() == !data[PAGE];
        check("and made longer again", ok);
        let less = mremap(grown, 80 * PAGE, 2 * PAGE, 0);
        check(
            "and shorter",
            less == grown && *less.cast::<u8>().add(PAGE + 3) == !data[2 * PAGE + 3],
        );
        munmap(less, 2 * PAGE);
        munmap(area, 8 * PAGE);
    }

    // A file that ends in the middle of a page: zeros to the end of it.
    let short = root.join("mapped-short");
    fs::write(&short, &data[..PAGE + 904]).unwrap();
    let g = File::open(&short).unwrap();
    let m = map(&g, 2 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, 0);
    check(
        "past the end of the file a mapped page is zeros",
        m[..PAGE + 904] == data[..PAGE + 904] && m[PAGE + 904..].iter().all(|b| *b == 0),
    );
    // SAFETY: as above.
    unsafe { munmap(m.as_mut_ptr().cast(), 2 * PAGE) };

    // A page the file ends before is not memory: the kernel will not
    // copy there, and the program that touches it gets SIGBUS.
    let g = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&short)
        .unwrap();
    let m = map(&g, 4 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, 0);
    let past = os_error(f.read_at(&mut m[2 * PAGE..3 * PAGE], 0));
    check(
        "a read into a mapping past the end of its file is EFAULT",
        past == Some(EFAULT),
    );
    SHORT_FD.store(
        std::os::fd::AsRawFd::as_raw_fd(&g),
        std::sync::atomic::Ordering::SeqCst,
    );
    // SAFETY: the handler makes one system call and counts.
    let before = unsafe { signal(SIGBUS, on_bus as *const () as usize) };
    // SAFETY: inside the mapping; the handler makes the file reach it.
    let byte = unsafe { std::ptr::read_volatile(m.as_ptr().add(2 * PAGE + 5)) };
    // SAFETY: puts back what the runtime had installed.
    unsafe { signal(SIGBUS, before) };
    check(
        "touching a mapping past the end of its file is SIGBUS",
        BUS_ERRORS.load(std::sync::atomic::Ordering::SeqCst) == 1 && byte == 0,
    );
    // SAFETY: as above.
    unsafe { munmap(m.as_mut_ptr().cast(), 4 * PAGE) };

    // The same pages wanted by several threads at once.
    let sum: u64 = data.iter().map(|b| u64::from(*b)).sum();
    let m: &'static [u8] = map(&f, len, PROT_READ, MAP_PRIVATE, 0);
    let sums: Vec<u64> = (0..4)
        .map(|_| std::thread::spawn(move || m.iter().map(|b| u64::from(*b)).sum::<u64>()))
        .collect::<Vec<_>>()
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect();
    check(
        "four threads read one mapping",
        sums.iter().all(|s| *s == sum),
    );
    // SAFETY: as above; the threads that read it have ended.
    unsafe { munmap(m.as_ptr().cast_mut().cast(), len) };
    fs::remove_file(&copy).unwrap();
    fs::remove_file(&short).unwrap();
    fs::remove_file(&path).unwrap();
}

/// A shared mapping that is written to: memory that is the file.
fn shared(root: &Path) {
    let path = root.join("shared");
    let len = 64 * PAGE;
    let data = pattern(len, 33);
    fs::write(&path, &data).unwrap();
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let m = map(&f, len, PROT_READ | PROT_WRITE, MAP_SHARED, 0);
    // In a page that was read first, in one that was not, and across
    // two.
    let seen = m[3 * PAGE] == data[3 * PAGE];
    m[3 * PAGE + 1] = !data[3 * PAGE + 1];
    m[9 * PAGE + 100..9 * PAGE + 105].copy_from_slice(b"first");
    m[20 * PAGE - 2..20 * PAGE + 2].copy_from_slice(b"edge");
    let mut expect = data.clone();
    expect[3 * PAGE + 1] = !data[3 * PAGE + 1];
    expect[9 * PAGE + 100..9 * PAGE + 105].copy_from_slice(b"first");
    expect[20 * PAGE - 2..20 * PAGE + 2].copy_from_slice(b"edge");
    let mut back = vec![0u8; len];
    f.read_exact_at(&mut back, 0).unwrap();
    check(
        "a write to a shared mapping is a write to the file",
        seen && back == expect,
    );

    // The kernel writes there too: a read into the mapping, in pages
    // nobody touched, changes the file read into.
    let other = root.join("shared-source");
    fs::write(&other, pattern(3 * PAGE, 34)).unwrap();
    let n = File::open(&other)
        .unwrap()
        .read_at(&mut m[40 * PAGE + 9..43 * PAGE + 9], 0)
        .unwrap();
    expect[40 * PAGE + 9..43 * PAGE + 9].copy_from_slice(&pattern(3 * PAGE, 34));
    f.read_exact_at(&mut back, 0).unwrap();
    check(
        "a read into a shared mapping changes its file",
        n == 3 * PAGE && back == expect,
    );

    // What the file is told to keep, it has; and what is written after
    // that is not forgotten because the page was written out once. The
    // second change is checked from outside, once the VM is gone.
    // SAFETY: a range this program mapped.
    let synced = unsafe { msync(m.as_mut_ptr().cast(), len, MS_SYNC) };
    m[9 * PAGE + 100..9 * PAGE + 106].copy_from_slice(b"second");
    expect[9 * PAGE + 100..9 * PAGE + 106].copy_from_slice(b"second");
    m[50 * PAGE] = 0x77;
    expect[50 * PAGE] = 0x77;
    f.read_exact_at(&mut back, 0).unwrap();
    check(
        "a shared mapping is written to again after msync",
        synced == 0 && back == expect,
    );
    // SAFETY: the mapping made above, not used again.
    unsafe { munmap(m.as_mut_ptr().cast(), len) };
    f.read_exact_at(&mut back, 0).unwrap();
    check("the file keeps it once the mapping is gone", back == expect);
    fs::write(root.join("shared.expect"), &expect).unwrap();

    // A hole: the mapping and the file are the same pages there too.
    let sparse = root.join("shared-sparse");
    let g = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&sparse)
        .unwrap();
    g.set_len(8 * PAGE as u64).unwrap();
    let m = map(&g, 8 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, 0);
    let empty = m[3 * PAGE..4 * PAGE].iter().all(|b| *b == 0);
    g.write_all_at(b"through the file", 3 * PAGE as u64 + 7)
        .unwrap();
    m[5 * PAGE + 1] = 0x11;
    let mut one = [0u8; 2];
    g.read_exact_at(&mut one, 5 * PAGE as u64).unwrap();
    check(
        "a hole mapped shared is written both ways",
        empty && &m[3 * PAGE + 7..3 * PAGE + 23] == b"through the file" && one == [0, 0x11],
    );
    // A file cut short under its mapping: the pages past the end are
    // gone from the mapping, not left as memory nobody keeps.
    let touched = m[6 * PAGE];
    g.set_len(2 * PAGE as u64).unwrap();
    SHORT_FD.store(
        std::os::fd::AsRawFd::as_raw_fd(&g),
        std::sync::atomic::Ordering::SeqCst,
    );
    let errors = BUS_ERRORS.load(std::sync::atomic::Ordering::SeqCst);
    // SAFETY: as in `mapped`: the handler makes the file reach the page.
    let after = unsafe {
        let before = signal(SIGBUS, on_bus as *const () as usize);
        let byte = std::ptr::read_volatile(m.as_ptr().add(3 * PAGE + 7));
        signal(SIGBUS, before);
        byte
    };
    check(
        "a page cut off from under a mapping is SIGBUS, then zeros",
        touched == 0
            && BUS_ERRORS.load(std::sync::atomic::Ordering::SeqCst) == errors + 1
            && after == 0,
    );
    // SAFETY: as above.
    unsafe { munmap(m.as_mut_ptr().cast(), 8 * PAGE) };

    // Only who may write to the file may map it to write.
    let r = File::open(&path).unwrap();
    // SAFETY: the kernel refuses the first; the second is a mapping this
    // program makes and gives up.
    unsafe {
        let rfd = std::os::fd::AsRawFd::as_raw_fd(&r);
        let denied = mmap(
            std::ptr::null_mut(),
            PAGE,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            rfd,
            0,
        );
        let denied =
            denied as isize == -1 && std::io::Error::last_os_error().raw_os_error() == Some(EACCES);
        let ro = mmap(std::ptr::null_mut(), PAGE, PROT_READ, MAP_SHARED, rfd, 0);
        let opened = mprotect(ro, PAGE, PROT_READ | PROT_WRITE);
        let refused =
            opened == -1 && std::io::Error::last_os_error().raw_os_error() == Some(EACCES);
        // Privately it may: the file is not written.
        let own = mmap(
            std::ptr::null_mut(),
            PAGE,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE,
            rfd,
            0,
        );
        check(
            "a file open only to read is not mapped shared to write",
            denied && ro as isize != -1 && refused && own as isize != -1,
        );
        munmap(ro, PAGE);
        munmap(own, PAGE);
    }
    fs::remove_file(&other).unwrap();
    fs::remove_file(&sparse).unwrap();
}

/// The file of the program that is running is its memory: it cannot be
/// written to.
fn itself() {
    let Some(me) = std::env::args().next().filter(|me| Path::new(me).is_file()) else {
        return;
    };
    let write = os_error(OpenOptions::new().write(true).open(&me));
    let cut = os_error(OpenOptions::new().write(true).truncate(true).open(&me));
    check(
        "the running program cannot be opened for writing",
        write == Some(ETXTBSY) && cut == Some(ETXTBSY) && File::open(&me).is_ok(),
    );
}

fn names(root: &Path) {
    let dir = root.join("d/e/f");
    fs::create_dir_all(&dir).unwrap();
    check(
        "directories nest",
        dir.is_dir() && fs::metadata(root.join("d")).unwrap().nlink() == 3,
    );
    for name in ["one", "two", "three"] {
        fs::write(dir.join(name), name).unwrap();
    }
    fs::create_dir(dir.join("sub")).unwrap();
    let mut seen: Vec<(String, bool)> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().into_string().unwrap(),
                e.file_type().unwrap().is_dir(),
            )
        })
        .collect();
    seen.sort();
    let want = [
        ("one", false),
        ("sub", true),
        ("three", false),
        ("two", false),
    ];
    check(
        "a directory lists its entries with their types",
        seen.iter().map(|(n, d)| (n.as_str(), *d)).eq(want),
    );

    // Many entries: several directory blocks, removed in another order.
    let many = root.join("many");
    fs::create_dir(&many).unwrap();
    for i in 0..600 {
        fs::write(
            many.join(format!("file-with-a-longer-name-{i:04}")),
            [i as u8],
        )
        .unwrap();
    }
    check(
        "six hundred entries are all listed",
        fs::read_dir(&many).unwrap().count() == 600,
    );
    for i in (0..600).filter(|i| i % 3 != 0) {
        fs::remove_file(many.join(format!("file-with-a-longer-name-{i:04}"))).unwrap();
    }
    let left: Vec<_> = fs::read_dir(&many)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    check(
        "after removing two thirds the rest are there",
        left.len() == 200 && fs::read(many.join("file-with-a-longer-name-0300")).unwrap() == [44],
    );

    fs::rename(dir.join("one"), dir.join("uno")).unwrap();
    check(
        "a renamed file answers to the new name only",
        !dir.join("one").exists() && fs::read(dir.join("uno")).unwrap() == b"one",
    );
    fs::rename(dir.join("two"), dir.join("uno")).unwrap();
    check(
        "a rename replaces what had the name",
        fs::read(dir.join("uno")).unwrap() == b"two" && !dir.join("two").exists(),
    );
    fs::rename(root.join("d/e"), root.join("moved")).unwrap();
    check(
        "a renamed directory takes its contents along",
        fs::read(root.join("moved/f/three")).unwrap() == b"three"
            && fs::metadata(root.join("d")).unwrap().nlink() == 2,
    );
    check(
        "a directory cannot move into itself",
        os_error(fs::rename(root.join("moved"), root.join("moved/f/inside"))) == Some(EINVAL),
    );

    let target = root.join("moved/f/three");
    fs::hard_link(&target, root.join("hard")).unwrap();
    let meta = fs::metadata(root.join("hard")).unwrap();
    check(
        "a hard link is the same file",
        meta.nlink() == 2 && meta.ino() == fs::metadata(&target).unwrap().ino(),
    );
    std::os::unix::fs::symlink("moved/f/three", root.join("soft")).unwrap();
    check(
        "a symbolic link leads to its target",
        fs::read(root.join("soft")).unwrap() == b"three"
            && fs::read_link(root.join("soft")).unwrap() == Path::new("moved/f/three"),
    );
    check(
        "the link itself is a link",
        fs::symlink_metadata(root.join("soft"))
            .unwrap()
            .file_type()
            .is_symlink(),
    );
    std::os::unix::fs::symlink("nowhere", root.join("dangling")).unwrap();
    check(
        "a link to nothing is not found, but is there",
        fs::read(root.join("dangling")).unwrap_err().kind() == ErrorKind::NotFound
            && fs::symlink_metadata(root.join("dangling")).is_ok(),
    );
    std::os::unix::fs::symlink("loop", root.join("loop")).unwrap();
    check(
        "a link to itself is a loop",
        os_error(fs::read(root.join("loop"))) == Some(ELOOP),
    );
    std::os::unix::fs::symlink("moved", root.join("dirlink")).unwrap();
    check(
        "a link to a directory is walked through",
        fs::read(root.join("dirlink/f/uno")).unwrap() == b"two",
    );
}

fn removal(root: &Path) {
    let path = root.join("doomed");
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    f.write_all(&pattern(100_000, 3)).unwrap();
    fs::remove_file(&path).unwrap();
    check("a removed file has no name", !path.exists());
    f.write_all(b"still here").unwrap();
    let mut back = Vec::new();
    f.seek(SeekFrom::Start(0)).unwrap();
    f.read_to_end(&mut back).unwrap();
    check(
        "an open file outlives its name",
        back.len() == 100_010
            && back[..100_000] == pattern(100_000, 3)[..]
            && f.metadata().unwrap().nlink() == 0,
    );
    drop(f);

    check(
        "a directory with entries is not removed",
        os_error(fs::remove_dir(root.join("moved"))) == Some(ENOTEMPTY),
    );
    check(
        "a file is not a directory to remove",
        os_error(fs::remove_dir(root.join("hard"))) == Some(ENOTDIR),
    );
    // Linux says EISDIR; POSIX allows EPERM.
    check(
        "a directory is not a file to remove",
        matches!(
            os_error(fs::remove_file(root.join("moved"))),
            Some(EISDIR | 1)
        ),
    );
    fs::remove_dir_all(root.join("moved")).unwrap();
    check(
        "a tree is removed",
        !root.join("moved").exists() && fs::metadata(root.join("hard")).unwrap().nlink() == 1,
    );
}

/// A write whose data ends in memory that is not there, over a part of
/// the file that had nothing: what arrived is in the file and the rest
/// reads as zeros, not as what the pages held before.
fn short_write(root: &Path) {
    use std::os::unix::fs::FileExt;
    // Memory that was full of something else and is free again.
    let junk = root.join("junk");
    fs::write(&junk, vec![0xa5u8; 4 << 20]).unwrap();
    fs::remove_file(&junk).unwrap();
    // Three pages of data, the last of them taken away.
    // SAFETY: an anonymous mapping of this function's own.
    let src = unsafe {
        let p = mmap(
            std::ptr::null_mut(),
            3 * PAGE,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            -1,
            0,
        );
        assert!(p as isize != -1);
        std::slice::from_raw_parts_mut(p.cast::<u8>(), 3 * PAGE)
    };
    src[..2 * PAGE].copy_from_slice(&pattern(2 * PAGE, 77));
    // SAFETY: the last page of the mapping above; nothing refers to it.
    assert_eq!(
        unsafe { munmap(src.as_mut_ptr().add(2 * PAGE).cast(), PAGE) },
        0
    );
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(root.join("short"))
        .unwrap();
    f.set_len(8 * PAGE as u64).unwrap();
    // From 100 bytes into the data: the second page of the file gets all
    // but its last 100 bytes, and the third nothing.
    // SAFETY: the kernel is given a range that ends in unmapped memory,
    // which is the point; nothing here reads it.
    let asked = unsafe { std::slice::from_raw_parts(src.as_ptr().add(100), 3 * PAGE - 100) };
    let wrote = f.write_at(asked, PAGE as u64);
    check(
        "a write that runs into unmapped memory writes what came before it",
        matches!(wrote, Ok(n) if n == 2 * PAGE - 100),
    );
    let mut back = vec![0xffu8; 8 * PAGE];
    f.read_exact_at(&mut back, 0).unwrap();
    let end = PAGE + 2 * PAGE - 100;
    check(
        "and the file holds that and zeros everywhere else",
        back[..PAGE].iter().all(|b| *b == 0)
            && back[PAGE..end] == src[100..2 * PAGE]
            && back[end..].iter().all(|b| *b == 0),
    );
    // The same once it has been to the disk and back.
    f.sync_all().unwrap();
    check(
        "and its length did not change",
        f.metadata().unwrap().len() == 8 * PAGE as u64,
    );
    fs::remove_file(root.join("short")).unwrap();
}

fn errors(root: &Path) {
    check(
        "a missing file is not found",
        fs::read(root.join("missing")).unwrap_err().kind() == ErrorKind::NotFound,
    );
    check(
        "a missing directory on the way is not found",
        File::create(root.join("missing/x")).unwrap_err().kind() == ErrorKind::NotFound,
    );
    check(
        "create_new refuses a name in use",
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(root.join("a.txt"))
            .unwrap_err()
            .kind()
            == ErrorKind::AlreadyExists,
    );
    check(
        "mkdir refuses a name in use",
        fs::create_dir(root.join("a.txt")).unwrap_err().kind() == ErrorKind::AlreadyExists,
    );
    check(
        "a directory is not opened for writing",
        os_error(OpenOptions::new().write(true).open(root)) == Some(EISDIR),
    );
    check(
        "a file is not a directory on the way",
        os_error(fs::read(root.join("a.txt/x"))) == Some(ENOTDIR),
    );
    check(
        "a name of 256 bytes is too long",
        os_error(File::create(root.join("n".repeat(256)))) == Some(ENAMETOOLONG),
    );
    check(
        "a name of 255 bytes is not",
        File::create(root.join("n".repeat(255))).is_ok(),
    );
    check(
        "reading a directory as a file fails",
        os_error(fs::read(root)) == Some(EISDIR),
    );
    let read_only = OpenOptions::new()
        .read(true)
        .custom_flags(0)
        .open(root.join("a.txt"))
        .unwrap();
    check(
        "a file opened for reading is not written",
        (&read_only).write(b"x").is_err(),
    );
}

/// A descriptor is an `int`: Linux reads the low 32 bits of its register,
/// and C code may leave the high ones as they were. PostgreSQL 17.12's
/// `opendir` passes `AT_FDCWD` that way.
fn descriptor_width(root: &Path) {
    #[cfg(target_arch = "x86_64")]
    const OPENAT: i64 = 257;
    #[cfg(target_arch = "aarch64")]
    const OPENAT: i64 = 56;
    const CLOSE: i64 = if OPENAT == 257 { 3 } else { 57 };
    let open = |dirfd: u64, name: &[u8]| {
        // SAFETY: a NUL-terminated name; the descriptor is closed below.
        let fd = unsafe { syscall(OPENAT, dirfd, name.as_ptr(), 0i64, 0i64) };
        if fd >= 0 {
            // SAFETY: the descriptor just opened.
            unsafe { syscall(CLOSE, fd) };
        }
        fd
    };
    std::env::set_current_dir(root).unwrap();
    check(
        "AT_FDCWD in the low 32 bits of the register is the working directory",
        open(0xffff_ff9c, b"a.txt\0") >= 0,
    );
    let dir = File::open(root).unwrap();
    let fd = std::os::fd::AsRawFd::as_raw_fd(&dir) as u64;
    check(
        "a directory descriptor with the high bits set is that descriptor",
        open(0xdead_beef_0000_0000 | fd, b"a.txt\0") >= 0,
    );
    std::env::set_current_dir("/").unwrap();
}

fn attributes(root: &Path) {
    let path = root.join("a.txt");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    check(
        "chmod changes the permission bits",
        fs::metadata(&path).unwrap().permissions().mode() & 0o7777 == 0o640,
    );
    let when = SystemTime::UNIX_EPOCH + Duration::new(1_600_000_000, 123_000_000);
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(when)
        .unwrap();
    check(
        "a modification time can be set",
        fs::metadata(&path).unwrap().modified().unwrap() == when,
    );
    let before = SystemTime::now();
    fs::write(&path, b"again").unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    check(
        "a write stamps the file with the time",
        modified >= before - Duration::from_secs(2)
            && modified <= SystemTime::now() + Duration::from_secs(2),
    );

    let old = std::env::current_dir().unwrap();
    std::env::set_current_dir(root.join("d")).unwrap();
    fs::write("relative", b"here").unwrap();
    check(
        "a relative name starts at the working directory",
        fs::read(root.join("d/relative")).unwrap() == b"here",
    );
    check(
        "the working directory has a path",
        std::env::current_dir().unwrap() == root.join("d").canonicalize().unwrap(),
    );
    check("`..` leads up", fs::read("../a.txt").unwrap() == b"again");
    std::env::set_current_dir(old).unwrap();
}

fn threads(root: &Path) {
    let shared = root.join("shared.log");
    File::create(&shared).unwrap();
    let workers: Vec<_> = (0..4)
        .map(|t| {
            let (root, shared) = (root.to_path_buf(), shared.clone());
            std::thread::spawn(move || {
                let dir = root.join(format!("t{t}"));
                fs::create_dir(&dir).unwrap();
                let mut log = OpenOptions::new().append(true).open(&shared).unwrap();
                for i in 0..150 {
                    let path = dir.join(format!("f{i}"));
                    fs::write(&path, pattern(1000 + i * 37, (t * 1000 + i) as u64)).unwrap();
                    log.write_all(format!("thread {t} wrote file {i:03}\n").as_bytes())
                        .unwrap();
                    if i % 3 == 0 {
                        fs::rename(&path, dir.join(format!("g{i}"))).unwrap();
                    }
                }
                (0..150).all(|i| {
                    let name = if i % 3 == 0 {
                        format!("g{i}")
                    } else {
                        format!("f{i}")
                    };
                    fs::read(dir.join(name)).unwrap()
                        == pattern(1000 + i * 37, (t * 1000 + i) as u64)
                })
            })
        })
        .collect();
    check(
        "four threads each keep their own files",
        workers.into_iter().all(|w| w.join().unwrap()),
    );
    let log = fs::read_to_string(&shared).unwrap();
    let mut lines: Vec<&str> = log.lines().collect();
    lines.sort();
    lines.dedup();
    check(
        "appends from four threads never overlap",
        log.len() == 600 * 24
            && lines.len() == 600
            && lines.iter().all(|l| l.starts_with("thread ")),
    );
}

/// `sync_file_range`, the call a database makes to spread its writes.
fn range_sync(root: &Path) {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(root.join("ranges"))
        .unwrap();
    let data = pattern(64 * PAGE, 7);
    f.write_all_at(&data, 0).unwrap();
    let fd = std::os::fd::AsRawFd::as_raw_fd(&f);
    let errno = || std::io::Error::last_os_error().raw_os_error();
    // SAFETY: a descriptor and numbers.
    let (hint, order, bad, pipe) = unsafe {
        let hint = sync_file_range(fd, 8 * PAGE as i64, 16 * PAGE as i64, 2);
        let order = sync_file_range(fd, 0, 0, 1 | 2 | 4);
        let bad = (sync_file_range(fd, 0, 0, 8), errno());
        let pipe = (sync_file_range(0, 0, 0, 2), errno());
        (hint, order, bad, pipe)
    };
    check(
        "a range of a file is asked onto the disk, as a hint and as an order",
        hint == 0 && order == 0,
    );
    check(
        "an unknown way of asking is refused, and so is a descriptor with no ranges",
        bad == (-1, Some(22)) && pipe.0 == -1 && matches!(pipe.1, Some(29 | 9)),
    );
    let mut back = vec![0u8; data.len()];
    f.read_exact_at(&mut back, 0).unwrap();
    check("and the file is what was written", back == data);
    fs::remove_file(root.join("ranges")).unwrap();
}

/// The flags that ask for durable writes are kept and told. That they are
/// kept to is what `cargo xtask powercut` checks.
fn status_flags(root: &Path) {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    const F_GETFL: i32 = 3;
    const F_SETFL: i32 = 4;
    const O_APPEND: i32 = 0o2000;
    const O_DSYNC: i32 = 0o10000;
    const O_SYNC: i32 = 0o4010000;
    const O_DIRECT: i32 = if cfg!(target_arch = "x86_64") {
        0o40000
    } else {
        0o200000
    };
    const ALL: i32 = O_APPEND | O_SYNC | O_DIRECT;
    let path = root.join("flags");
    let open = |flags: i32| {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(flags)
            .open(&path)
            .unwrap()
    };
    // SAFETY: a descriptor and numbers.
    let told = |f: &File| unsafe { fcntl(f.as_raw_fd(), F_GETFL) } & ALL;
    // SAFETY: as above.
    let set = |f: &File, flags: i32| unsafe { fcntl(f.as_raw_fd(), F_SETFL, flags) };
    check(
        "a file says it was opened with O_SYNC, O_DSYNC or O_DIRECT",
        [O_SYNC, O_DSYNC, O_DIRECT]
            .iter()
            .all(|&flags| told(&open(flags)) == flags),
    );
    let f = open(O_DSYNC);
    check(
        "O_DIRECT is set and taken away later, and O_DSYNC stays",
        set(&f, O_DIRECT) == 0
            && told(&f) == O_DIRECT | O_DSYNC
            && set(&f, 0) == 0
            && told(&f) == O_DSYNC,
    );
    let null = OpenOptions::new().write(true).open("/dev/null").unwrap();
    check(
        "a device has no O_DIRECT",
        set(&null, O_DIRECT) == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(22)
            && told(&null) == 0,
    );
    let mut f = open(O_SYNC | O_APPEND);
    f.write_all(b"one ").unwrap();
    f.write_all(b"two").unwrap();
    check(
        "what is written with O_SYNC is in the file",
        fs::read(&path).unwrap() == b"one two",
    );
    fs::remove_file(&path).unwrap();
}

/// `sendfile`, as a web server sends a file: to a socket, to another
/// file, from where the file is or from an offset of its own.
fn send_file(root: &Path) {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    let data = pattern(300 * 1024 + 17, 11);
    fs::write(root.join("send"), &data).unwrap();
    let mut from = File::open(root.join("send")).unwrap();
    let errno = || std::io::Error::last_os_error().raw_os_error();

    // To a socket, all of it, while the other end reads.
    let (a, mut b) = UnixStream::pair().unwrap();
    let reader = std::thread::spawn(move || {
        let mut got = Vec::new();
        b.read_to_end(&mut got).unwrap();
        got
    });
    let mut sent = 0;
    while sent < data.len() {
        // SAFETY: two descriptors, and no offset: the file's own position.
        let n = unsafe {
            sendfile(
                a.as_raw_fd(),
                from.as_raw_fd(),
                std::ptr::null_mut(),
                1 << 20,
            )
        };
        if n <= 0 {
            break;
        }
        sent += n as usize;
    }
    drop(a);
    let got = reader.join().unwrap();
    check(
        "sendfile moves a file to a socket, every byte in order",
        sent == data.len() && got == data,
    );
    check(
        "and the file's position is where it stopped",
        from.stream_position().unwrap() == data.len() as u64,
    );

    // From an offset of its own: the file's position does not move.
    from.seek(SeekFrom::Start(5)).unwrap();
    let to = File::create(root.join("sent")).unwrap();
    let mut offset: i64 = 1000;
    // SAFETY: as above, with an offset the call reads and writes.
    let n = unsafe { sendfile(to.as_raw_fd(), from.as_raw_fd(), &mut offset, 70_000) };
    check(
        "from an offset to another file, which gets those bytes",
        n == 70_000 && fs::read(root.join("sent")).unwrap() == data[1000..71_000],
    );
    check(
        "the offset moves and the file's position does not",
        offset == 71_000 && from.stream_position().unwrap() == 5,
    );
    // Past the end: nothing, and no error.
    let mut end = data.len() as i64;
    // SAFETY: as above.
    let n = unsafe { sendfile(to.as_raw_fd(), from.as_raw_fd(), &mut end, 10) };
    check("past the end it sends nothing", n == 0);

    // What has no positions cannot be sent from.
    let (r, _other) = UnixStream::pair().unwrap();
    // SAFETY: as above.
    let (n, e) = unsafe {
        (
            sendfile(to.as_raw_fd(), r.as_raw_fd(), std::ptr::null_mut(), 10),
            errno(),
        )
    };
    check("from a socket it is EINVAL", n == -1 && e == Some(EINVAL));
    fs::remove_file(root.join("send")).unwrap();
    fs::remove_file(root.join("sent")).unwrap();
}

/// One `struct inotify_event`: watch, mask, cookie and name.
type Event = (i32, u32, u32, String);

/// Every event waiting on `fd`, which is non-blocking.
fn events(fd: i32) -> Vec<Event> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: a buffer of our own, and its length.
        let n = unsafe { read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            return out;
        }
        let mut at = 0;
        while at < n as usize {
            let word = |i: usize| u32::from_le_bytes(buf[at + i..at + i + 4].try_into().unwrap());
            let len = word(12) as usize;
            let name = &buf[at + 16..at + 16 + len];
            let name = name.split(|b| *b == 0).next().unwrap_or_default();
            out.push((
                word(0) as i32,
                word(4),
                word(8),
                String::from_utf8_lossy(name).into_owned(),
            ));
            at += 16 + len;
        }
    }
}

/// `inotify`, as a program that reloads its configuration uses it: a
/// directory watched for names that come and go, a file for its writes.
fn watches(root: &Path) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    const IN_MODIFY: u32 = 0x2;
    const IN_ATTRIB: u32 = 0x4;
    const IN_CLOSE_WRITE: u32 = 0x8;
    const IN_MOVED_FROM: u32 = 0x40;
    const IN_MOVED_TO: u32 = 0x80;
    const IN_CREATE: u32 = 0x100;
    const IN_DELETE: u32 = 0x200;
    const IN_DELETE_SELF: u32 = 0x400;
    const IN_IGNORED: u32 = 0x8000;
    const IN_ONLYDIR: u32 = 0x0100_0000;
    const IN_ISDIR: u32 = 0x4000_0000;
    const IN_NONBLOCK: i32 = 0o4000;
    const IN_CLOEXEC: i32 = 0o2000000;
    const EAGAIN: i32 = 11;
    let errno = || std::io::Error::last_os_error().raw_os_error();
    let dir = root.join("watched");
    fs::create_dir(&dir).unwrap();
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).unwrap();

    // SAFETY: plain calls on descriptors and strings of our own.
    let fd = unsafe { inotify_init1(IN_NONBLOCK | IN_CLOEXEC) };
    check("inotify_init1 gives a descriptor", fd >= 0);
    let all = IN_CREATE | IN_DELETE | IN_MOVED_FROM | IN_MOVED_TO | IN_ATTRIB | IN_DELETE_SELF;
    // SAFETY: as above.
    let wd = unsafe { inotify_add_watch(fd, c(&dir).as_ptr(), all | IN_ONLYDIR) };
    check("a directory is watched", wd >= 1);
    // SAFETY: as above.
    let (n, e) = unsafe { (read(fd, [0u8; 64].as_mut_ptr().cast(), 64), errno()) };
    check(
        "with nothing done, a read is EAGAIN",
        n == -1 && e == Some(EAGAIN),
    );

    fs::write(dir.join("a.conf"), b"one").unwrap();
    fs::create_dir(dir.join("sub")).unwrap();
    fs::rename(dir.join("a.conf"), dir.join("b.conf")).unwrap();
    fs::remove_file(dir.join("b.conf")).unwrap();
    fs::remove_dir(dir.join("sub")).unwrap();
    let got = events(fd);
    let names: Vec<(u32, &str)> = got.iter().map(|e| (e.1, e.3.as_str())).collect();
    check(
        "it is told of a file and a directory made, a rename and two removals, in order",
        names
            == [
                (IN_CREATE, "a.conf"),
                (IN_CREATE | IN_ISDIR, "sub"),
                (IN_MOVED_FROM, "a.conf"),
                (IN_MOVED_TO, "b.conf"),
                (IN_DELETE, "b.conf"),
                (IN_DELETE | IN_ISDIR, "sub"),
            ],
    );
    check(
        "every event is of the watch, and a rename's two halves share a cookie",
        got.iter().all(|e| e.0 == wd) && got[2].2 != 0 && got[2].2 == got[3].2,
    );

    // The same file watched again keeps its number; a file is told of its
    // own writes and of its close.
    fs::write(dir.join("c.conf"), b"x").unwrap();
    // SAFETY: as above.
    let again = unsafe { inotify_add_watch(fd, c(&dir).as_ptr(), all) };
    check("watching it again keeps the number", again == wd);
    // SAFETY: as above.
    let file_wd = unsafe {
        inotify_add_watch(
            fd,
            c(&dir.join("c.conf")).as_ptr(),
            IN_MODIFY | IN_CLOSE_WRITE,
        )
    };
    // SAFETY: as above.
    let (bad, e) = unsafe {
        (
            inotify_add_watch(fd, c(&dir.join("c.conf")).as_ptr(), IN_MODIFY | IN_ONLYDIR),
            errno(),
        )
    };
    check(
        "IN_ONLYDIR on a file is ENOTDIR",
        bad == -1 && e == Some(ENOTDIR),
    );
    let _ = events(fd);
    {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(dir.join("c.conf"))
            .unwrap();
        f.write_all(b"y").unwrap();
    }
    let got = events(fd);
    check(
        "a write and a close of the file are told to its watch",
        got.iter().any(|e| e.0 == file_wd && e.1 == IN_MODIFY)
            && got.iter().any(|e| e.0 == file_wd && e.1 == IN_CLOSE_WRITE),
    );

    // Removing a watch says IN_IGNORED, and a second time is EINVAL.
    // SAFETY: as above.
    let removed = unsafe { inotify_rm_watch(fd, file_wd) };
    // SAFETY: as above.
    let (twice, e) = unsafe { (inotify_rm_watch(fd, file_wd), errno()) };
    let got = events(fd);
    check(
        "a watch removed says IN_IGNORED once, and cannot be removed again",
        removed == 0
            && got.iter().any(|e| e.0 == file_wd && e.1 == IN_IGNORED)
            && twice == -1
            && e == Some(EINVAL),
    );

    // A directory removed tells its own watch, which then ends.
    fs::remove_file(dir.join("c.conf")).unwrap();
    fs::remove_dir(&dir).unwrap();
    let got = events(fd);
    check(
        "the watched directory's removal is IN_DELETE_SELF and then IN_IGNORED",
        got.iter()
            .map(|e| (e.0, e.1))
            .rev()
            .take(2)
            .collect::<Vec<_>>()
            == [(wd, IN_IGNORED), (wd, IN_DELETE_SELF)],
    );
    // SAFETY: our descriptor.
    unsafe { close(fd) };
}

fn main() {
    let root = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| "/work".into()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    if let Ok(fixture) = fs::read("/fixture/hello.txt") {
        check(
            "a file put in the image by the host is read",
            fixture == b"hello from the host\n",
        );
        let big = fs::read("/fixture/pattern.bin").unwrap();
        check("so is a larger one", big == pattern(1 << 20 | 5, 99));
        check(
            "and a link among them",
            fs::read_link("/fixture/link").unwrap() == Path::new("hello.txt"),
        );
    }
    contents(&root);
    big(&root);
    mapped(&root);
    shared(&root);
    itself();
    names(&root);
    removal(&root);
    errors(&root);
    descriptor_width(&root);
    short_write(&root);
    range_sync(&root);
    status_flags(&root);
    send_file(&root);
    watches(&root);
    attributes(&root);
    threads(&root);
    // For whoever reads the disk after the VM is gone.
    fs::write(
        root.join("persist.txt"),
        "written by the guest\n".repeat(1000),
    )
    .unwrap();
    println!("files: ok");
}
