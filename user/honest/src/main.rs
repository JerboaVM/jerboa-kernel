//! Requests a kernel could say yes to and do nothing about: an append
//! that lands elsewhere, a time limit nobody keeps, memory that was to be
//! wiped in a child. Each is asked for here, and what came of it looked
//! at: it was done, or the kernel said that it was not.
//!
//! `honest DIR` checks what one process can see; `honest DIR fork` adds
//! what takes two. The program passes on Linux too, run as root: what
//! only this kernel answers, for what it does not have, is asked with
//! `jerboa` as one more argument. The last line is `honest: ok`.
//!
//! The C library is declared by hand: the test programs have no
//! dependencies, and musl is linked in by `std`.

use std::ffi::{CString, c_char, c_void};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::ptr::null_mut;
use std::time::{Duration, Instant};

const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EBADF: i32 = 9;
const EAGAIN: i32 = 11;
const ENOMEM: i32 = 12;
const EACCES: i32 = 13;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const EMFILE: i32 = 24;
const ENOSPC: i32 = 28;
const ENOPROTOOPT: i32 = 92;
const EOPNOTSUPP: i32 = 95;
const ENETUNREACH: i32 = 101;
const EINPROGRESS: i32 = 115;

const O_APPEND: i32 = 0o2000;
const O_PATH: i32 = 0o10000000;
const SOL_SOCKET: i32 = 1;
const SO_BROADCAST: i32 = 6;
const SO_SNDBUF: i32 = 7;
const SO_PASSCRED: i32 = 16;
const SO_RCVTIMEO: i32 = 20;
const SO_SNDTIMEO: i32 = 21;
const TCP: i32 = 6;
const TCP_MAXSEG: i32 = 2;
const TCP_CORK: i32 = 3;
const TCP_NODELAY: i32 = 1;
const TCP_SYNCNT: i32 = 7;
const TCP_QUICKACK: i32 = 12;
const TCP_CONGESTION: i32 = 13;
const TCP_USER_TIMEOUT: i32 = 18;
const TCP_ULP: i32 = 31;
const IP: i32 = 0;
const IP_TOS: i32 = 1;
const IP_TTL: i32 = 2;
const IP_PKTINFO: i32 = 8;
const IP_RECVTTL: i32 = 12;
const IP_RECVTOS: i32 = 13;
const IP_ADD_MEMBERSHIP: i32 = 35;
const IPV6: i32 = 41;
const IPV6_V6ONLY: i32 = 26;
const IPV6_RECVPKTINFO: i32 = 49;
const IPV6_PKTINFO: i32 = 50;
const MSG_OOB: i32 = 1;
const MSG_CTRUNC: i32 = 8;
const MSG_DONTWAIT: i32 = 0x40;
const MSG_ERRQUEUE: i32 = 0x2000;
const MSG_WAITFORONE: i32 = 0x10000;
const RW: i32 = 3;
const MAP_SHARED: i32 = 1;
const MAP_PRIVATE: i32 = 2;
const MAP_SHARED_VALIDATE: i32 = 3;
const MAP_ANON: i32 = 0x20;
const MAP_HUGETLB: i32 = 0x40000;
const MAP_SYNC: i32 = 0x80000;
const FAILED: *mut c_void = usize::MAX as *mut c_void;
const PAGE: usize = 4096;
const RLIMIT_CORE: i32 = 4;
const RLIMIT_NOFILE: i32 = 7;

#[repr(C)]
#[derive(Clone, Copy)]
struct Iovec {
    base: *mut u8,
    len: usize,
}

#[repr(C)]
struct Msg {
    name: *mut c_void,
    name_len: u32,
    iov: *mut Iovec,
    iov_len: usize,
    control: *mut u8,
    control_len: usize,
    flags: i32,
}

#[repr(C)]
struct Mmsg {
    msg: Msg,
    len: u32,
}

unsafe extern "C" {
    fn setsockopt(fd: i32, level: i32, name: i32, value: *const c_void, len: u32) -> i32;
    fn getsockopt(fd: i32, level: i32, name: i32, value: *mut c_void, len: *mut u32) -> i32;
    fn send(fd: i32, buf: *const u8, len: usize, flags: i32) -> isize;
    fn recv(fd: i32, buf: *mut u8, len: usize, flags: i32) -> isize;
    fn socket(domain: i32, kind: i32, protocol: i32) -> i32;
    fn connect(fd: i32, addr: *const c_void, len: u32) -> i32;
    fn syscall(nr: i64, ...) -> i64;
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64)
    -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
    fn madvise(addr: *mut c_void, len: usize, advice: i32) -> i32;
    fn memfd_create(name: *const c_char, flags: u32) -> i32;
    fn inotify_init1(flags: i32) -> i32;
    fn inotify_add_watch(fd: i32, path: *const c_char, mask: u32) -> i32;
    fn getrlimit(resource: i32, limit: *mut [u64; 2]) -> i32;
    fn setrlimit(resource: i32, limit: *const [u64; 2]) -> i32;
    fn fallocate(fd: i32, mode: i32, offset: i64, len: i64) -> i32;
    fn open(path: *const c_char, flags: i32, ...) -> i32;
    fn dup(fd: i32) -> i32;
    fn close(fd: i32) -> i32;
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn _exit(code: i32) -> !;
}

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const SENDMSG: i64 = 46;
    pub const RECVMSG: i64 = 47;
    pub const RECVMMSG: i64 = 299;
}
#[cfg(target_arch = "aarch64")]
mod nr {
    pub const SENDMSG: i64 = 211;
    pub const RECVMSG: i64 = 212;
    pub const RECVMMSG: i64 = 243;
}
const FACCESSAT2: i64 = 439;

fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// The error of a call that answers -1, or 0.
fn error_of(result: i32) -> i32 {
    if result == -1 { errno() } else { 0 }
}

fn set(fd: &impl AsRawFd, level: i32, name: i32, value: i32) -> i32 {
    // SAFETY: the value outlives the call.
    error_of(unsafe { setsockopt(fd.as_raw_fd(), level, name, (&raw const value).cast(), 4) })
}

fn set_bytes(fd: &impl AsRawFd, level: i32, name: i32, value: &[u8]) -> i32 {
    // SAFETY: as above.
    error_of(unsafe {
        setsockopt(
            fd.as_raw_fd(),
            level,
            name,
            value.as_ptr().cast(),
            value.len() as u32,
        )
    })
}

fn get(fd: &impl AsRawFd, level: i32, name: i32) -> Result<i32, i32> {
    let (mut value, mut len) = (0i32, 4u32);
    // SAFETY: both are writable and as long as they say.
    let r = unsafe {
        getsockopt(
            fd.as_raw_fd(),
            level,
            name,
            (&raw mut value).cast(),
            &raw mut len,
        )
    };
    match error_of(r) {
        0 => Ok(value),
        e => Err(e),
    }
}

fn pair() -> (TcpStream, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    (a, l.accept().unwrap().0)
}

fn appends(dir: &Path) {
    let path = dir.join("append");
    fs::write(&path, b"aaaa").unwrap();
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_APPEND)
        .open(&path)
        .unwrap();
    assert_eq!(f.write_at(b"b", 0).unwrap(), 1);
    assert_eq!(fs::read(&path).unwrap(), b"aaaab");
    println!("honest: a write at a place in a file open for appending goes to its end");
}

fn space(dir: &Path) {
    let path = dir.join("space");
    let f = File::create(&path).unwrap();
    let allocate = |offset: i64, len: i64| {
        // SAFETY: plain numbers.
        error_of(unsafe { fallocate(f.as_raw_fd(), 0, offset, len) })
    };
    // More than any disk these run on.
    assert_eq!(allocate(0, 1 << 42), ENOSPC);
    assert_eq!(f.metadata().unwrap().len(), 0, "a refusal changes nothing");
    let mib = 8i64 << 20;
    assert_eq!(allocate(0, mib), 0);
    let meta = f.metadata().unwrap();
    assert_eq!(meta.len(), mib as u64);
    assert!(
        meta.blocks() * 512 >= mib as u64,
        "{} blocks",
        meta.blocks()
    );
    let mut first = [1u8; 64];
    File::open(&path)
        .unwrap()
        .read_exact_at(&mut first, 4 << 20)
        .unwrap();
    assert_eq!(first, [0; 64]);
    for block in 0..(mib / PAGE as i64) {
        f.write_at(&[7; PAGE], (block * PAGE as i64) as u64)
            .unwrap();
    }
    f.sync_all().unwrap();
    let blocks = f.metadata().unwrap().blocks();
    assert!(
        blocks * 512 < 2 * mib as u64,
        "{blocks} blocks once written"
    );
    fs::remove_file(&path).unwrap();
    println!("honest: space asked for is set aside, or refused when there is not as much");
}

fn full_disk(dir: &Path) {
    // Only where the disk is small and its own: others fill it, and the
    // file that asked first still has its space.
    let f = File::create(dir.join("first")).unwrap();
    let len = 4usize << 20;
    // SAFETY: plain numbers.
    assert_eq!(
        unsafe { fallocate(f.as_raw_fd(), 0, 0, len as i64) },
        0,
        "{}",
        errno()
    );
    let mut other = File::create(dir.join("other")).unwrap();
    let chunk = vec![9u8; 1 << 20];
    let mut n = 0;
    let full = loop {
        match other.write(&chunk) {
            Ok(k) => n += k,
            Err(e) => break e.raw_os_error(),
        }
        assert!(n < 4 << 30, "the disk does not fill");
    };
    assert_eq!(full, Some(ENOSPC));
    for at in (0..len).step_by(PAGE) {
        f.write_at(&[5; PAGE], at as u64)
            .unwrap_or_else(|e| panic!("at {at} of {len}: {e}"));
    }
    f.sync_all().unwrap();
    drop(other);
    fs::remove_file(dir.join("other")).unwrap();
    fs::remove_file(dir.join("first")).unwrap();
    println!("honest: a file with space set aside is written on a disk others filled");
}

fn limits() {
    let read = |resource| {
        let mut l = [0u64; 2];
        // SAFETY: room for the answer.
        assert_eq!(unsafe { getrlimit(resource, &raw mut l) }, 0);
        l
    };
    // SAFETY: the limit outlives the call.
    let write = |resource, l: [u64; 2]| error_of(unsafe { setrlimit(resource, &raw const l) });
    let was = read(RLIMIT_NOFILE);
    assert_eq!(write(RLIMIT_NOFILE, [10, 5]), EINVAL);
    assert_eq!(write(RLIMIT_NOFILE, [20, was[1]]), 0);
    assert_eq!(read(RLIMIT_NOFILE), [20, was[1]]);
    let mut open = Vec::new();
    let e = loop {
        // SAFETY: standard output is open.
        match unsafe { dup(1) } {
            -1 => break errno(),
            fd => open.push(fd),
        }
        assert!(open.len() < 100, "no limit");
    };
    assert_eq!(e, EMFILE);
    assert_eq!(open.last(), Some(&19));
    for fd in open {
        // SAFETY: this program's own.
        unsafe { close(fd) };
    }
    assert_eq!(write(RLIMIT_NOFILE, was), 0);
    assert_eq!(write(RLIMIT_NOFILE, [1 << 40, 1 << 40]), EPERM);
    let core = read(RLIMIT_CORE);
    assert_eq!(write(RLIMIT_CORE, [0, core[1]]), 0);
    assert_eq!(read(RLIMIT_CORE), [0, core[1]]);
    println!("honest: a limit on descriptors is kept to, and every limit told back");
}

fn memory(dir: &Path) {
    let f = File::options()
        .read(true)
        .write(true)
        .open(dir.join("append"))
        .unwrap();
    let map = |flags, fd| {
        // SAFETY: a new mapping, wherever there is room.
        let m = unsafe { mmap(null_mut(), PAGE, RW, flags, fd, 0) };
        if m == FAILED { Err(errno()) } else { Ok(m) }
    };
    assert_eq!(
        map(MAP_SHARED_VALIDATE | MAP_SYNC, f.as_raw_fd()),
        Err(EOPNOTSUPP)
    );
    let m = map(MAP_SHARED_VALIDATE, f.as_raw_fd()).unwrap();
    // SAFETY: mapped above.
    assert_eq!(unsafe { munmap(m, PAGE) }, 0);
    assert_eq!(map(MAP_SHARED_VALIDATE | MAP_ANON, -1), Err(EINVAL));
    // SAFETY: a name that ends in zero.
    let fd = unsafe { OwnedFd::from_raw_fd(memfd_create(c"honest".as_ptr(), 0)) };
    // SAFETY: plain numbers.
    assert_eq!(unsafe { fallocate(fd.as_raw_fd(), 0, 0, 8192) }, 0);
    let a = map(MAP_SHARED, fd.as_raw_fd()).unwrap().cast::<u8>();
    let b = map(MAP_SHARED, fd.as_raw_fd()).unwrap().cast::<u8>();
    // SAFETY: both are a page of the same memory, for as long as this
    // block.
    unsafe {
        a.write_volatile(7);
        assert_eq!(b.read_volatile(), 7);
        assert_eq!(madvise(a.cast(), PAGE, 9), 0, "MADV_REMOVE: {}", errno());
        assert_eq!((a.read_volatile(), b.read_volatile()), (0, 0));
        b.write_volatile(8);
        assert_eq!(a.read_volatile(), 8);
        munmap(a.cast(), PAGE);
        munmap(b.cast(), PAGE);
    }
    #[cfg(target_arch = "x86_64")]
    {
        let low = map(MAP_PRIVATE | MAP_ANON | 0x40, -1).unwrap();
        assert!((low as usize) < 1 << 31, "{low:?}");
    }
    println!("honest: shared memory that is removed is empty for all who map it");
}

fn timeouts() {
    let (a, b) = pair();
    a.set_write_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let big = vec![1u8; 1 << 20];
    let mut sent = 0;
    // Each send either moves something or gives up in its time.
    let e = loop {
        let from = Instant::now();
        match (&a).write(&big) {
            Ok(n) => sent += n,
            Err(e) => {
                let took = from.elapsed();
                assert!(took >= Duration::from_millis(190), "{took:?}");
                break e;
            }
        }
        assert!(sent < 1 << 30, "the peer reads nothing");
    };
    assert_eq!(e.raw_os_error(), Some(EAGAIN));
    // The connection is as it was: what was taken arrives, and there is
    // room again.
    let mut left = sent;
    let mut buf = vec![0u8; 1 << 16];
    while left > 0 {
        left -= (&b).read(&mut buf).unwrap();
    }
    assert_eq!((&a).write(b"more").unwrap(), 4);

    // A listener that waits for a time.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let ms = |n: i64| {
        let mut tv = [0u8; 16];
        tv[8..].copy_from_slice(&(n * 1000).to_le_bytes());
        tv
    };
    assert_eq!(set_bytes(&l, SOL_SOCKET, SO_RCVTIMEO, &ms(200)), 0);
    let from = Instant::now();
    assert_eq!(l.accept().unwrap_err().raw_os_error(), Some(EAGAIN));
    assert!(from.elapsed() >= Duration::from_millis(190));

    // And the time a connection that answers nothing may take.
    assert_eq!(set(&a, TCP, TCP_USER_TIMEOUT, 5000), 0);
    assert_eq!(get(&a, TCP, TCP_USER_TIMEOUT), Ok(5000));
    assert_eq!(set(&a, TCP, TCP_USER_TIMEOUT, -1), EINVAL);
    assert_eq!(set(&a, TCP, TCP_SYNCNT, 2), 0);
    assert_eq!(get(&a, TCP, TCP_SYNCNT), Ok(2));
    println!("honest: a send, an accept and a silent peer are waited for as long as was said");
}

/// To an address of the network the card is on where nobody is.
fn nobody_there(ip: [u8; 4]) {
    // SAFETY: plain numbers; the descriptor is owned from here.
    let s = unsafe { OwnedFd::from_raw_fd(socket(2, 1, 0)) };
    let mut tv = [0u8; 16];
    tv[8..].copy_from_slice(&300_000i64.to_le_bytes());
    assert_eq!(set_bytes(&s, SOL_SOCKET, SO_SNDTIMEO, &tv), 0);
    let mut to = [0u8; 16];
    to[0] = 2;
    to[2..4].copy_from_slice(&81u16.to_be_bytes());
    to[4..8].copy_from_slice(&ip);
    let from = Instant::now();
    // SAFETY: the address outlives the call.
    let e = error_of(unsafe { connect(s.as_raw_fd(), to.as_ptr().cast(), 16) });
    assert_eq!(e, EINPROGRESS);
    let took = from.elapsed();
    assert!(
        took >= Duration::from_millis(290) && took < Duration::from_secs(3),
        "{took:?}"
    );
    println!("honest: connecting gives up after the time a send may take");
}

/// One received message: its bytes, its ancillary data and its flags.
type Received = (Vec<u8>, Vec<(i32, i32, Vec<u8>)>, i32);

fn receive(fd: &impl AsRawFd, room: usize, flags: i32) -> Result<Received, i32> {
    let mut data = [0u8; 256];
    let mut control = [0u64; 32];
    let mut iov = Iovec {
        base: data.as_mut_ptr(),
        len: data.len(),
    };
    let mut msg = Msg {
        name: null_mut(),
        name_len: 0,
        iov: &raw mut iov,
        iov_len: 1,
        control: control.as_mut_ptr().cast(),
        control_len: room,
        flags: 0,
    };
    // SAFETY: the message describes buffers that outlive the call.
    let n = unsafe { syscall(nr::RECVMSG, i64::from(fd.as_raw_fd()), &raw mut msg, flags) };
    if n < 0 {
        return Err(errno());
    }
    let bytes: Vec<u8> = control.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut rest = &bytes[..msg.control_len];
    let mut items = Vec::new();
    while rest.len() >= 16 {
        let word = |at: usize| i32::from_le_bytes(rest[at..at + 4].try_into().unwrap());
        let len = word(0) as usize;
        items.push((word(8), word(12), rest[16..len].to_vec()));
        rest = &rest[len.next_multiple_of(8).min(rest.len())..];
    }
    Ok((data[..n as usize].to_vec(), items, msg.flags))
}

/// Sends `data` with one item of ancillary data. Returns the error.
fn send_with(fd: &impl AsRawFd, data: &[u8], level: i32, kind: i32, value: &[u8]) -> i32 {
    let mut control = Vec::new();
    control.extend_from_slice(&(16 + value.len() as u64).to_le_bytes());
    control.extend_from_slice(&level.to_le_bytes());
    control.extend_from_slice(&kind.to_le_bytes());
    control.extend_from_slice(value);
    control.resize(control.len().next_multiple_of(8), 0);
    let mut iov = Iovec {
        base: data.as_ptr().cast_mut(),
        len: data.len(),
    };
    let msg = Msg {
        name: null_mut(),
        name_len: 0,
        iov: &raw mut iov,
        iov_len: 1,
        control: control.as_mut_ptr(),
        control_len: control.len(),
        flags: 0,
    };
    // SAFETY: the message describes buffers that outlive the call.
    let n = unsafe { syscall(nr::SENDMSG, i64::from(fd.as_raw_fd()), &raw const msg, 0) };
    if n < 0 { errno() } else { 0 }
}

fn datagrams() {
    let r = UdpSocket::bind("0.0.0.0:0").unwrap();
    let port = r.local_addr().unwrap().port();
    let s = UdpSocket::bind("0.0.0.0:0").unwrap();
    s.connect(("127.0.0.1", port)).unwrap();
    s.send(b"plain").unwrap();
    let (data, items, _) = receive(&r, 256, 0).unwrap();
    assert_eq!((data.as_slice(), items.len()), (&b"plain"[..], 0));
    for name in [IP_PKTINFO, IP_RECVTTL, IP_RECVTOS] {
        assert_eq!(get(&r, IP, name), Ok(0));
        assert_eq!(set(&r, IP, name, 1), 0);
        assert_eq!(get(&r, IP, name), Ok(1));
    }
    assert_eq!(set(&s, IP, IP_TTL, 9), 0);
    assert_eq!(get(&s, IP, IP_TTL), Ok(9));
    assert_eq!(set(&s, IP, IP_TTL, 300), EINVAL);
    assert_eq!(set_bytes(&s, IP, IP_TOS, &[0x10]), 0);
    s.send(b"told").unwrap();
    let info = [&1i32.to_le_bytes()[..], &[127, 0, 0, 1], &[127, 0, 0, 1]].concat();
    let (data, items, flags) = receive(&r, 256, 0).unwrap();
    assert_eq!(data, b"told");
    assert_eq!(
        items,
        [
            (IP, IP_PKTINFO, info.clone()),
            (IP, IP_TTL, 9i32.to_le_bytes().to_vec()),
            (IP, IP_TOS, vec![0x10]),
        ]
    );
    assert_eq!(flags & MSG_CTRUNC, 0);
    // Room for the first only: the program is told that there was more.
    s.send(b"cut").unwrap();
    let (_, items, flags) = receive(&r, 32, 0).unwrap();
    assert_eq!(items, [(IP, IP_PKTINFO, info)]);
    assert_eq!(flags & MSG_CTRUNC, MSG_CTRUNC);
    // One datagram with a time to live of its own, and from an address.
    assert_eq!(send_with(&s, b"own", IP, IP_TTL, &33i32.to_le_bytes()), 0);
    let (_, items, _) = receive(&r, 256, 0).unwrap();
    assert_eq!(items[1], (IP, IP_TTL, 33i32.to_le_bytes().to_vec()));
    assert_eq!(send_with(&s, b"what", IP, 99, &[0; 4]), EINVAL);
    let from = [&[0u8; 4][..], &[127, 0, 0, 5], &[0; 4]].concat();
    let any = UdpSocket::bind("0.0.0.0:0").unwrap();
    any.connect(("127.0.0.1", port)).unwrap();
    assert_eq!(send_with(&any, b"from", IP, IP_PKTINFO, &from), 0);
    let mut buf = [0u8; 16];
    let (_, who) = r.recv_from(&mut buf).unwrap();
    assert_eq!(who.ip().to_string(), "127.0.0.5");
    let elsewhere = [&[0u8; 4][..], &[192, 0, 2, 1], &[0; 4]].concat();
    assert_eq!(
        send_with(&any, b"no", IP, IP_PKTINFO, &elsewhere),
        ENETUNREACH,
        "an address of another machine"
    );

    // As a socket of the other family tells it.
    let r = UdpSocket::bind("[::]:0").unwrap();
    assert_eq!(set(&r, IPV6, IPV6_RECVPKTINFO, 1), 0);
    s.connect(("127.0.0.1", r.local_addr().unwrap().port()))
        .unwrap();
    s.send(b"six").unwrap();
    let (_, items, _) = receive(&r, 256, 0).unwrap();
    let mut info = vec![0u8; 20];
    info[10..16].copy_from_slice(&[0xff, 0xff, 127, 0, 0, 1]);
    info[16] = 1;
    assert_eq!(items, [(IPV6, IPV6_PKTINFO, info)]);
    println!(
        "honest: a datagram comes with the address, time to live and service it was sent with"
    );
}

fn flags() {
    let r = UdpSocket::bind("127.0.0.1:0").unwrap();
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.connect(r.local_addr().unwrap()).unwrap();
    // To everybody only for who says so.
    let to_all = UdpSocket::bind("0.0.0.0:0").unwrap();
    assert_eq!(get(&to_all, SOL_SOCKET, SO_BROADCAST), Ok(0));
    let e = to_all.send_to(b"x", "255.255.255.255:9").unwrap_err();
    assert_eq!(e.raw_os_error(), Some(EACCES));
    assert_eq!(set(&to_all, SOL_SOCKET, SO_BROADCAST, 1), 0);
    assert_eq!(get(&to_all, SOL_SOCKET, SO_BROADCAST), Ok(1));

    let mut buf = [0u8; 16];
    let mut take = |fd: i32, flags: i32| {
        // SAFETY: the buffer outlives the call.
        let n = unsafe { recv(fd, buf.as_mut_ptr(), 16, flags) };
        if n < 0 { Err(errno()) } else { Ok(n) }
    };
    s.send(b"data").unwrap();
    let errors = MSG_ERRQUEUE | MSG_DONTWAIT;
    assert_eq!(take(r.as_raw_fd(), errors), Err(EAGAIN));
    assert_eq!(take(r.as_raw_fd(), 0), Ok(4));

    // Several at once: the first is waited for and not the rest.
    let several = |count: usize, flags: i32, timeout: Option<[i64; 2]>| {
        let mut data = [[0u8; 8]; 4];
        let mut iov = data.each_mut().map(|d| Iovec {
            base: d.as_mut_ptr(),
            len: 8,
        });
        let base = iov.as_mut_ptr();
        let mut v: [Mmsg; 4] = std::array::from_fn(|i| Mmsg {
            msg: Msg {
                name: null_mut(),
                name_len: 0,
                // SAFETY: one of the four.
                iov: unsafe { base.add(i) },
                iov_len: 1,
                control: null_mut(),
                control_len: 0,
                flags: 0,
            },
            len: 0,
        });
        let mut limit = timeout.unwrap_or_default();
        let at = if timeout.is_some() {
            &raw mut limit
        } else {
            null_mut()
        };
        // SAFETY: the messages describe buffers that outlive the call.
        let n = unsafe {
            syscall(
                nr::RECVMMSG,
                i64::from(r.as_raw_fd()),
                v.as_mut_ptr(),
                count,
                i64::from(flags),
                at,
            )
        };
        (n, limit)
    };
    s.send(b"1").unwrap();
    s.send(b"2").unwrap();
    assert_eq!(several(4, MSG_WAITFORONE, None).0, 2);
    // The time is over when the first has come: the second stays.
    s.send(b"1").unwrap();
    s.send(b"2").unwrap();
    assert_eq!(several(4, 0, Some([0, 1])), (1, [0, 0]));
    let (n, left) = several(1, 0, Some([5, 0]));
    assert_eq!(n, 1);
    assert_eq!(left[0], 4, "what was left of it is told");
    println!(
        "honest: a queue of errors has no data, and many messages take the time they are given"
    );
}

fn options(jerboa: bool) {
    let (t, _peer) = pair();
    let u = UdpSocket::bind("127.0.0.1:0").unwrap();
    for (fd, level) in [
        (t.as_raw_fd(), TCP),
        (t.as_raw_fd(), IP),
        (u.as_raw_fd(), IP),
    ] {
        // SAFETY: borrowed for the calls, and not closed.
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        assert_eq!(set(&fd, level, 12345, 1), ENOPROTOOPT);
        assert_eq!(get(&fd, level, 12345), Err(ENOPROTOOPT));
    }
    assert_eq!(set(&u, TCP, TCP_NODELAY, 1), ENOPROTOOPT);
    assert_eq!(set(&t, IPV6, IPV6_V6ONLY, 1), ENOPROTOOPT);
    assert_eq!(set_bytes(&t, TCP, TCP_CONGESTION, b"nonsense"), ENOENT);
    assert_eq!(set_bytes(&t, TCP, TCP_CONGESTION, b"reno"), 0);
    let mut name = [0u8; 16];
    let mut len = 16u32;
    // SAFETY: room for the name.
    let r = unsafe {
        getsockopt(
            t.as_raw_fd(),
            TCP,
            TCP_CONGESTION,
            name.as_mut_ptr().cast(),
            &raw mut len,
        )
    };
    assert_eq!((r, &name[..5]), (0, &b"reno\0"[..]));
    // Corked and not, the other choice is remembered.
    assert_eq!(set(&t, TCP, TCP_NODELAY, 1), 0);
    assert_eq!(set(&t, TCP, TCP_CORK, 1), 0);
    assert_eq!(get(&t, TCP, TCP_CORK), Ok(1));
    assert_eq!(get(&t, TCP, TCP_NODELAY), Ok(1));
    assert_eq!(set(&t, TCP, TCP_CORK, 0), 0);
    assert_eq!(get(&t, TCP, TCP_CORK), Ok(0));
    assert_eq!(set(&t, TCP, TCP_QUICKACK, 1), 0);
    assert_eq!(get(&t, TCP, TCP_QUICKACK), Ok(1));
    assert_eq!(get(&t, IP, IP_TTL), Ok(64));
    // What is taken for a size is a size.
    assert!(get(&t, TCP, TCP_MAXSEG).unwrap() > 500);
    assert_eq!(set(&t, SOL_SOCKET, SO_SNDBUF, 100_000), 0);
    assert!(get(&t, SOL_SOCKET, SO_SNDBUF).unwrap() >= 100_000);
    if jerboa {
        // What this kernel does not have, and Linux may.
        assert_eq!(set_bytes(&t, TCP, TCP_ULP, b"tls"), ENOENT);
        let group = [239, 1, 2, 3, 0, 0, 0, 0];
        assert_eq!(set_bytes(&u, IP, IP_ADD_MEMBERSHIP, &group), ENODEV);
        let (x, _y) = UnixStream::pair().unwrap();
        assert_eq!(set(&x, SOL_SOCKET, SO_PASSCRED, 1), ENOPROTOOPT);
        // SAFETY: the byte outlives the call.
        let n = unsafe { send(t.as_raw_fd(), b"!".as_ptr(), 1, MSG_OOB) };
        assert_eq!((n, errno()), (-1, EOPNOTSUPP));
        // SAFETY: a new mapping, if any.
        let m = unsafe {
            mmap(
                null_mut(),
                2 << 20,
                RW,
                MAP_PRIVATE | MAP_ANON | MAP_HUGETLB,
                -1,
                0,
            )
        };
        assert_eq!((m, errno()), (FAILED, ENOMEM));
    }
    println!("honest: an option nobody knows is refused, and the others are told back");
}

fn watches(dir: &Path) {
    const IN_ACCESS: u32 = 0x1;
    const IN_MODIFY: u32 = 0x2;
    const IN_ATTRIB: u32 = 0x4;
    const IN_CLOSE_WRITE: u32 = 0x8;
    const IN_CLOSE_NOWRITE: u32 = 0x10;
    const IN_OPEN: u32 = 0x20;
    const IN_CREATE: u32 = 0x100;
    let dir = dir.join("watched");
    fs::create_dir(&dir).unwrap();
    let was = File::create(dir.join("was")).unwrap();
    // SAFETY: a plain number.
    let mut watch = unsafe { File::from_raw_fd(inotify_init1(0o4000)) };
    let path = CString::new(dir.to_str().unwrap()).unwrap();
    // SAFETY: the path ends in zero.
    let wd = unsafe { inotify_add_watch(watch.as_raw_fd(), path.as_ptr(), 0xfff) };
    assert!(wd > 0);
    let mut told = || {
        let mut buf = [0u8; 4096];
        let n = watch.read(&mut buf).unwrap_or(0);
        let mut events = Vec::new();
        let mut at = 0;
        while at < n {
            let word = |i: usize| u32::from_le_bytes(buf[at + i..at + i + 4].try_into().unwrap());
            let len = word(12) as usize;
            let name = &buf[at + 16..at + 16 + len];
            let name = name.split(|b| *b == 0).next().unwrap();
            events.push((word(4), String::from_utf8(name.to_vec()).unwrap()));
            at += 16 + len;
        }
        events
    };
    let of = |name: &str, masks: &[u32]| -> Vec<(u32, String)> {
        masks.iter().map(|m| (*m, name.to_string())).collect()
    };
    fs::write(dir.join("new"), b"text").unwrap();
    assert_eq!(
        told(),
        of("new", &[IN_CREATE, IN_OPEN, IN_MODIFY, IN_CLOSE_WRITE])
    );
    let mut f = File::open(dir.join("new")).unwrap();
    f.read_exact(&mut [0; 4]).unwrap();
    drop(f);
    assert_eq!(told(), of("new", &[IN_OPEN, IN_ACCESS, IN_CLOSE_NOWRITE]));
    // Open since before the watch, and by a name that changed since.
    fs::rename(dir.join("was"), dir.join("is")).unwrap();
    told();
    (&was).write_all(b"x").unwrap();
    assert_eq!(told(), of("is", &[IN_MODIFY]));
    let mut mode = fs::metadata(dir.join("is")).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o600);
    fs::set_permissions(dir.join("is"), mode).unwrap();
    assert_eq!(told(), of("is", &[IN_ATTRIB]));
    println!("honest: a directory that is watched tells of what happens to its files");
}

fn names(dir: &Path) {
    let path = dir.join("append");
    let name = CString::new(path.to_str().unwrap()).unwrap();
    // `OpenOptions` drops the flag: musl counts it as an access mode.
    // SAFETY: the path ends in zero; the descriptor is owned from here.
    let f = unsafe { File::from_raw_fd(open(name.as_ptr(), O_PATH)) };
    let e = f.read_at(&mut [0; 4], 0).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(EBADF));
    assert_eq!(f.metadata().unwrap().len(), 5);
    let link = dir.join("dangling");
    std::os::unix::fs::symlink("nowhere", &link).unwrap();
    let link = CString::new(link.to_str().unwrap()).unwrap();
    let access = |flags: i64| {
        // SAFETY: the path ends in zero.
        let r = unsafe { syscall(FACCESSAT2, -100i64, link.as_ptr(), 0i64, flags) };
        error_of(r as i32)
    };
    assert_eq!(access(0), ENOENT);
    assert_eq!(access(0x100), 0, "the link itself is there");
    assert_eq!(access(0x4000_0000), EINVAL);
    println!("honest: a descriptor that only names a file does not read it");
}

fn children() {
    let page = |advice: i32| {
        // SAFETY: a new mapping, and this process's own.
        unsafe {
            let m = mmap(null_mut(), PAGE, RW, MAP_PRIVATE | MAP_ANON, -1, 0);
            assert_ne!(m, FAILED);
            m.cast::<u8>().write_volatile(42);
            assert_eq!(madvise(m, PAGE, advice), 0, "advice {advice}: {}", errno());
            m.cast::<u8>()
        }
    };
    const DONTFORK: i32 = 10;
    const DOFORK: i32 = 11;
    const WIPEONFORK: i32 = 18;
    const KEEPONFORK: i32 = 19;
    let (kept, wiped, gone) = (page(DOFORK), page(WIPEONFORK), page(DONTFORK));
    let again = page(WIPEONFORK);
    // SAFETY: mapped above; a file's memory is not wiped.
    unsafe {
        assert_eq!(madvise(again.cast(), PAGE, KEEPONFORK), 0);
        let shared = mmap(null_mut(), PAGE, RW, MAP_SHARED | MAP_ANON, -1, 0);
        assert_eq!(madvise(shared, PAGE, WIPEONFORK), -1);
        assert_eq!(errno(), EINVAL);
    }
    let run = |child: &dyn Fn() -> i32| {
        // SAFETY: the child only reads its memory and ends.
        unsafe {
            match fork() {
                0 => _exit(child()),
                pid => {
                    assert!(pid > 0, "fork: {}", errno());
                    let mut status = 0;
                    assert_eq!(waitpid(pid, &raw mut status, 0), pid);
                    status
                }
            }
        }
    };
    // SAFETY: mapped in the child as well, and in the last case the read
    // is what ends it.
    let reads = |p: *mut u8| i32::from(unsafe { p.read_volatile() });
    assert_eq!(run(&|| reads(kept)) >> 8, 42);
    assert_eq!(run(&|| reads(again)) >> 8, 42);
    assert_eq!(run(&|| reads(wiped)) >> 8, 0);
    // Asked for once, a child of a child finds it wiped too.
    let twice = || {
        // SAFETY: as above.
        unsafe { wiped.write_volatile(43) };
        run(&|| reads(wiped)) >> 8
    };
    assert_eq!(run(&twice) >> 8, 0);
    assert_eq!(run(&|| reads(gone)) & 0x7f, 11, "a fault in the child");
    // SAFETY: this process's own.
    assert_eq!(
        unsafe { (wiped.read_volatile(), gone.read_volatile()) },
        (42, 42)
    );
    println!("honest: a child finds wiped, or not at all, the memory that was to be so");
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args.next().expect("a directory to work in");
    let dir = Path::new(&dir);
    let args: Vec<String> = args.collect();
    let asked = |what: &str| args.iter().any(|a| a == what);
    fs::create_dir_all(dir).unwrap();
    appends(dir);
    space(dir);
    limits();
    memory(dir);
    timeouts();
    datagrams();
    flags();
    options(asked("jerboa"));
    watches(dir);
    names(dir);
    if asked("full") {
        full_disk(dir);
    }
    if let Some(ip) = args.iter().find_map(|a| a.strip_prefix("nobody=")) {
        let mut octets = ip.split('.').map(|n| n.parse().unwrap());
        nobody_there(std::array::from_fn(|_| octets.next().unwrap()));
    }
    if asked("fork") {
        children();
    }
    println!("honest: ok");
}
