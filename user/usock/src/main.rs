//! Unix sockets, as a program uses them through the standard library and,
//! where that has no word for it, through the C library declared by hand.
//!
//! With a directory as its argument, sockets are bound to files in it;
//! without, only to abstract names, which need no disk.
//!
//! Every check prints a line; the last line is `usock: ok`.

use std::ffi::c_void;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram, UnixListener, UnixStream};
use std::thread;
use std::time::{Duration, Instant};

const AF_UNIX: i32 = 1;
const SOCK_SEQPACKET: i32 = 5;
const SOCK_NONBLOCK: i32 = 0o4000;
const SOL_SOCKET: i32 = 1;
const SO_TYPE: i32 = 3;
const SO_PEERCRED: i32 = 17;
const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;
const POLLHUP: i16 = 0x10;
const MSG_PEEK: i32 = 2;
const MSG_TRUNC: i32 = 0x20;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

unsafe extern "C" {
    fn socketpair(domain: i32, kind: i32, protocol: i32, fds: *mut i32) -> i32;
    fn poll(fds: *mut PollFd, n: u64, timeout: i32) -> i32;
    fn send(fd: i32, buf: *const c_void, len: usize, flags: i32) -> isize;
    fn recv(fd: i32, buf: *mut c_void, len: usize, flags: i32) -> isize;
    fn getsockopt(fd: i32, level: i32, name: i32, value: *mut c_void, len: *mut u32) -> i32;
    fn getpid() -> i32;
}

fn ok(what: &str) {
    println!("ok: {what}");
}

fn pattern(n: usize, salt: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(29).wrapping_add((i >> 7) as u8) ^ salt)
        .collect()
}

fn events(fd: i32, want: i16, timeout: i32) -> i16 {
    let mut p = PollFd {
        fd,
        events: want,
        revents: 0,
    };
    let n = unsafe { poll(&mut p, 1, timeout) };
    assert!(n >= 0, "poll");
    p.revents
}

fn pair_of_streams() {
    let (mut a, mut b) = UnixStream::pair().expect("socketpair");
    a.write_all(b"ping").unwrap();
    let mut buf = [0u8; 4];
    b.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ping");
    b.write_all(b"pong").unwrap();
    a.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"pong");
    assert!(a.local_addr().unwrap().is_unnamed());
    assert!(a.peer_addr().unwrap().is_unnamed());
    // Sixteen megabytes each way at once: far more than a socket holds,
    // so both writers wait for both readers.
    let size = 16 << 20;
    let (mut ar, mut br) = (a.try_clone().unwrap(), b.try_clone().unwrap());
    let reader_a = thread::spawn(move || {
        let mut got = vec![0u8; size];
        ar.read_exact(&mut got).unwrap();
        got
    });
    let reader_b = thread::spawn(move || {
        let mut got = vec![0u8; size];
        br.read_exact(&mut got).unwrap();
        got
    });
    let (to_b, to_a) = (pattern(size, 1), pattern(size, 2));
    let wb = {
        let to_a = to_a.clone();
        thread::spawn(move || {
            b.write_all(&to_a).unwrap();
            b
        })
    };
    a.write_all(&to_b).unwrap();
    let mut b = wb.join().unwrap();
    assert!(reader_b.join().unwrap() == to_b);
    assert!(reader_a.join().unwrap() == to_a);
    ok("a pair of streams carries sixteen megabytes each way at once");

    // Closing one way is the end of the file for the other end, which
    // can still answer.
    a.shutdown(std::net::Shutdown::Write).unwrap();
    let mut rest = Vec::new();
    b.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty());
    b.write_all(b"late").unwrap();
    a.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"late");
    // A peer that is gone: end of file to read, a broken pipe to write.
    drop(b);
    assert_eq!(a.read(&mut buf).unwrap(), 0);
    assert!(events(a.as_raw_fd(), POLLIN, 0) & POLLHUP != 0);
    let e = a.write_all(b"x").expect_err("nobody reads");
    assert_eq!(e.kind(), ErrorKind::BrokenPipe);
    ok("shutting one way and closing are seen by the other end");
}

fn waiting_and_not_waiting() {
    let (a, mut b) = UnixStream::pair().unwrap();
    a.set_nonblocking(true).unwrap();
    let mut buf = [0u8; 8];
    let e = (&a).read(&mut buf).expect_err("nothing to read");
    assert_eq!(e.kind(), ErrorKind::WouldBlock);
    assert_eq!(events(a.as_raw_fd(), POLLIN | POLLOUT, 0), POLLOUT);
    // Filled until it takes no more, it is not writable; read from, it is
    // again.
    let chunk = [7u8; 4096];
    let mut filled = 0usize;
    loop {
        match (&a).write(&chunk) {
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) => panic!("{e}"),
        }
        assert!(filled < 64 << 20, "a socket holds a bounded amount");
    }
    assert_eq!(events(a.as_raw_fd(), POLLOUT, 0), 0);
    let waiter = {
        let fd = a.as_raw_fd();
        thread::spawn(move || events(fd, POLLOUT, 5000))
    };
    let mut drain = vec![0u8; filled];
    b.read_exact(&mut drain).unwrap();
    assert_eq!(
        waiter.join().unwrap(),
        POLLOUT,
        "room is announced to who polls"
    );
    // A read with a time limit.
    b.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    let start = Instant::now();
    let e = b.read(&mut buf).expect_err("nothing arrives");
    assert!(matches!(
        e.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut
    ));
    assert!(start.elapsed() >= Duration::from_millis(50));
    // A blocked read is woken by a write.
    b.set_read_timeout(None).unwrap();
    let reader = thread::spawn(move || {
        let mut buf = [0u8; 2];
        b.read_exact(&mut buf).unwrap();
        buf
    });
    thread::sleep(Duration::from_millis(20));
    (&a).write_all(b"go").unwrap();
    assert_eq!(&reader.join().unwrap(), b"go");
    ok("a full socket makes its writer wait, and reading makes room");
}

fn serve(listener: UnixListener, addr: SocketAddr, what: &str) {
    let server = thread::spawn(move || {
        for _ in 0..3 {
            let (mut s, _) = listener.accept().expect("accept");
            let mut all = Vec::new();
            s.read_to_end(&mut all).unwrap();
            all.reverse();
            s.write_all(&all).unwrap();
        }
        listener
    });
    for i in 0..3u8 {
        let mut c = UnixStream::connect_addr(&addr).expect("connect");
        let data = pattern(70_000, i);
        // Before anybody accepts, the connection is made and takes data.
        c.write_all(&data).unwrap();
        c.shutdown(std::net::Shutdown::Write).unwrap();
        let mut back = Vec::new();
        c.read_to_end(&mut back).unwrap();
        back.reverse();
        assert!(back == data);
        let peer = c.peer_addr().unwrap();
        assert_eq!(peer.as_pathname(), addr.as_pathname());
        assert_eq!(peer.as_abstract_name(), addr.as_abstract_name());
    }
    let listener = server.join().unwrap();
    // A full queue makes a connection that does not wait fail, and
    // closing the listener ends the ones nobody accepted.
    drop(listener);
    let e = UnixStream::connect_addr(&addr).expect_err("nobody listens");
    assert!(
        matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound),
        "{e}"
    );
    ok(what);
}

fn abstract_names() {
    let addr = SocketAddr::from_abstract_name(b"jerboa\0test").unwrap();
    let listener = UnixListener::bind_addr(&addr).expect("bind an abstract name");
    let e = UnixListener::bind_addr(&addr).expect_err("the name is taken");
    assert_eq!(e.kind(), ErrorKind::AddrInUse);
    assert_eq!(
        listener.local_addr().unwrap().as_abstract_name(),
        Some(&b"jerboa\0test"[..])
    );
    serve(
        listener,
        addr.clone(),
        "a listener on an abstract name serves its connections",
    );
    // Closed, the name is free.
    drop(UnixListener::bind_addr(&addr).expect("the name is free again"));
}

fn unaccepted_connections_end_with_the_listener() {
    let addr = SocketAddr::from_abstract_name(b"jerboa-pending").unwrap();
    let listener = UnixListener::bind_addr(&addr).unwrap();
    let mut c = UnixStream::connect_addr(&addr).unwrap();
    c.write_all(b"anyone?").unwrap();
    drop(listener);
    let mut buf = [0u8; 8];
    assert_eq!(c.read(&mut buf).unwrap(), 0);
    ok("a connection nobody accepted ends when the listener closes");
}

fn names_that_are_files(dir: &str) {
    let path = format!("{dir}/sock");
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).expect("bind a path");
    let meta = std::fs::symlink_metadata(&path).expect("the socket is a file");
    assert!(std::os::unix::fs::FileTypeExt::is_socket(&meta.file_type()));
    let e = UnixListener::bind(&path).expect_err("the file exists");
    assert_eq!(e.kind(), ErrorKind::AddrInUse);
    let e = std::fs::File::open(&path).expect_err("a socket is not opened as a file");
    assert_eq!(e.raw_os_error(), Some(6), "{e}");
    let addr = SocketAddr::from_pathname(&path).unwrap();
    serve(
        listener,
        addr,
        "a listener on a file serves its connections",
    );
    // The file outlives the socket, and leads nowhere.
    let e = UnixStream::connect(&path).expect_err("nobody behind the file");
    assert_eq!(e.kind(), ErrorKind::ConnectionRefused);
    let e = UnixListener::bind(&path).expect_err("the file is still there");
    assert_eq!(e.kind(), ErrorKind::AddrInUse);
    std::fs::remove_file(&path).unwrap();
    drop(UnixListener::bind(&path).expect("removed, the name is free"));
    std::fs::remove_file(&path).unwrap();
    // Something that is not a socket.
    std::fs::write(format!("{dir}/plain"), b"x").unwrap();
    let e = UnixStream::connect(format!("{dir}/plain")).expect_err("a plain file");
    assert_eq!(e.kind(), ErrorKind::ConnectionRefused);
    let e = UnixStream::connect(format!("{dir}/nothing")).expect_err("no such file");
    assert_eq!(e.kind(), ErrorKind::NotFound);
    ok("a name that is a file is made by bind, found by connect and freed by unlink");
}

fn datagrams() {
    let (a, b) = UnixDatagram::pair().unwrap();
    a.send(b"one").unwrap();
    a.send(b"second").unwrap();
    let mut buf = [0u8; 64];
    // Messages keep their edges, and one longer than the room is cut.
    assert_eq!(b.recv(&mut buf[..2]).unwrap(), 2);
    assert_eq!(b.recv(&mut buf).unwrap(), 6);
    assert_eq!(&buf[..6], b"second");
    // With names: who receives learns who sent.
    let server_addr = SocketAddr::from_abstract_name(b"jerboa-dgram").unwrap();
    let client_addr = SocketAddr::from_abstract_name(b"jerboa-dgram-client").unwrap();
    let server = UnixDatagram::bind_addr(&server_addr).unwrap();
    let client = UnixDatagram::bind_addr(&client_addr).unwrap();
    client.send_to_addr(b"hello", &server_addr).unwrap();
    let (n, from) = server.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"hello");
    assert_eq!(from.as_abstract_name(), Some(&b"jerboa-dgram-client"[..]));
    server.send_to_addr(b"back", &from).unwrap();
    client.connect_addr(&server_addr).unwrap();
    assert_eq!(client.recv(&mut buf).unwrap(), 4);
    client.send(b"again").unwrap();
    assert_eq!(server.recv(&mut buf).unwrap(), 5);
    // Without a name, the sender is nobody.
    let anon = UnixDatagram::unbound().unwrap();
    anon.send_to_addr(b"who", &server_addr).unwrap();
    let (_, from) = server.recv_from(&mut buf).unwrap();
    assert!(from.is_unnamed());
    // The largest message, and one too large.
    let big = pattern(100_000, 3);
    let mut room = vec![0u8; 131_072];
    a.send(&big).unwrap();
    assert_eq!(b.recv(&mut room).unwrap(), big.len());
    assert!(room[..big.len()] == big[..]);
    let e = a
        .send(&vec![0u8; 1 << 20])
        .expect_err("too large for one message");
    assert_eq!(e.raw_os_error(), Some(90), "{e}");
    // To a name nobody has.
    drop(server);
    let e = anon
        .send_to_addr(b"x", &server_addr)
        .expect_err("nobody there");
    assert_eq!(e.kind(), ErrorKind::ConnectionRefused);
    ok("datagrams keep their edges and say who sent them");
}

fn packets() {
    let mut fds = [0i32; 2];
    let r = unsafe { socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK, 0, fds.as_mut_ptr()) };
    assert_eq!(r, 0, "socketpair of packets");
    let (a, b) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let mut kind = 0i32;
    let mut len = 4u32;
    let r = unsafe {
        getsockopt(
            a.as_raw_fd(),
            SOL_SOCKET,
            SO_TYPE,
            (&raw mut kind).cast(),
            &mut len,
        )
    };
    assert_eq!((r, kind), (0, SOCK_SEQPACKET));
    let mut cred = [0i32; 3];
    let mut len = 12u32;
    let r = unsafe {
        getsockopt(
            a.as_raw_fd(),
            SOL_SOCKET,
            SO_PEERCRED,
            cred.as_mut_ptr().cast(),
            &mut len,
        )
    };
    assert_eq!((r, len), (0, 12));
    assert_eq!(cred, [unsafe { getpid() }, 0, 0]);
    let mut buf = [0u8; 16];
    let n = unsafe { recv(b.as_raw_fd(), buf.as_mut_ptr().cast(), 16, 0) };
    assert_eq!(n, -1, "nothing yet, and the socket does not wait");
    assert_eq!(
        unsafe { send(a.as_raw_fd(), b"first".as_ptr().cast(), 5, 0) },
        5
    );
    assert_eq!(
        unsafe { send(a.as_raw_fd(), b"next!!".as_ptr().cast(), 6, 0) },
        6
    );
    // Looking does not take, and the real length can be asked for.
    let n = unsafe {
        recv(
            b.as_raw_fd(),
            buf.as_mut_ptr().cast(),
            2,
            MSG_PEEK | MSG_TRUNC,
        )
    };
    assert_eq!(n, 5);
    let n = unsafe { recv(b.as_raw_fd(), buf.as_mut_ptr().cast(), 16, 0) };
    assert_eq!((n, &buf[..5]), (5, &b"first"[..]));
    let n = unsafe { recv(b.as_raw_fd(), buf.as_mut_ptr().cast(), 16, 0) };
    assert_eq!(n, 6);
    // Unlike datagrams, packets have an end.
    drop(a);
    let n = unsafe { recv(b.as_raw_fd(), buf.as_mut_ptr().cast(), 16, 0) };
    assert_eq!(n, 0);
    ok("sequenced packets keep their edges and end when the peer closes");
}

fn many_threads() {
    // Eight writers and one reader on a stream: every byte arrives once.
    let (a, mut b) = UnixStream::pair().unwrap();
    let per = 200_000usize;
    let writers: Vec<_> = (0..8u8)
        .map(|i| {
            let mut a = a.try_clone().unwrap();
            thread::spawn(move || {
                for chunk in vec![i; per].chunks(1000) {
                    a.write_all(chunk).unwrap();
                }
            })
        })
        .collect();
    drop(a);
    let mut counts = [0usize; 8];
    let mut buf = vec![0u8; 65536];
    loop {
        let n = b.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        for byte in &buf[..n] {
            counts[usize::from(*byte)] += 1;
        }
    }
    for w in writers {
        w.join().unwrap();
    }
    assert_eq!(counts, [per; 8]);
    ok("eight threads write one stream and nothing is lost");
}

fn main() {
    let dir = std::env::args().nth(1);
    pair_of_streams();
    waiting_and_not_waiting();
    abstract_names();
    unaccepted_connections_end_with_the_listener();
    if let Some(dir) = &dir {
        std::fs::create_dir_all(dir).unwrap();
        names_that_are_files(dir);
    }
    datagrams();
    packets();
    many_threads();
    println!("usock: ok");
}
