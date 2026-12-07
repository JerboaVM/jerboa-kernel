//! Sockets, as a program uses them through the standard library.
//!
//! Without arguments everything runs over the loopback. `host ADDR PORT`
//! adds the network card: ADDR:PORT is a service on the other side that
//! sends back what it is sent, over TCP and over UDP; a last argument
//! `quit` tells that service to end. `serve PORT` waits for one
//! connection from outside and echoes it. `echo PORT` is that service:
//! every connection and every datagram, until a connection says `quit`.
//!
//! Every check prints a line; the last line is `net: ok`.

use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

fn ok(what: &str) {
    println!("ok: {what}");
}

fn pattern(n: usize, salt: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add((i >> 8) as u8) ^ salt)
        .collect()
}

fn listener() -> (TcpListener, SocketAddr) {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = l.local_addr().expect("local_addr");
    assert_ne!(addr.port(), 0, "a port was chosen");
    (l, addr)
}

fn echo_small() {
    let (l, addr) = listener();
    let server = thread::spawn(move || {
        let (mut s, peer) = l.accept().expect("accept");
        assert_eq!(peer.ip(), Ipv4Addr::LOCALHOST);
        let mut buf = [0u8; 5];
        s.read_exact(&mut buf).expect("server read");
        s.write_all(&buf).expect("server write");
        s.write_all(b"!").expect("server write");
    });
    let mut c = TcpStream::connect(addr).expect("connect");
    assert_eq!(c.peer_addr().unwrap(), addr);
    assert_eq!(c.local_addr().unwrap().ip(), Ipv4Addr::LOCALHOST);
    assert_ne!(c.local_addr().unwrap().port(), addr.port());
    c.write_all(b"hello").expect("client write");
    let mut back = Vec::new();
    c.read_to_end(&mut back).expect("client read");
    assert_eq!(back, b"hello!");
    server.join().unwrap();
    ok("a connection over the loopback carries a message and its answer, then end of file");
}

fn megabytes(n: usize) {
    let (l, addr) = listener();
    let size = n << 20;
    let server = thread::spawn(move || {
        let (mut s, _) = l.accept().expect("accept");
        let to_client = pattern(size / 2, 7);
        let mut w = s.try_clone().expect("clone");
        let writer = thread::spawn(move || {
            for piece in to_client.chunks(100_000) {
                w.write_all(piece).expect("server write");
            }
            w.shutdown(Shutdown::Write).expect("shutdown");
        });
        let mut got = Vec::new();
        s.read_to_end(&mut got).expect("server read");
        writer.join().unwrap();
        got
    });
    let mut c = TcpStream::connect(addr).expect("connect");
    let to_server = pattern(size, 3);
    let mut r = c.try_clone().expect("clone");
    let reader = thread::spawn(move || {
        let mut got = Vec::new();
        // Small reads, so the window opens and closes many times.
        let mut buf = [0u8; 3000];
        loop {
            match r.read(&mut buf).expect("client read") {
                0 => break,
                n => got.extend_from_slice(&buf[..n]),
            }
        }
        got
    });
    for piece in to_server.chunks(7919) {
        c.write_all(piece).expect("client write");
    }
    c.shutdown(Shutdown::Write).expect("shutdown");
    let at_server = server.join().unwrap();
    let at_client = reader.join().unwrap();
    assert_eq!(at_server.len(), size);
    assert!(
        at_server == to_server,
        "what the server got is what was sent"
    );
    assert!(at_client == pattern(size / 2, 7), "and what the client got");
    ok("megabytes cross both ways at once, intact, each side closing its half");
}

fn refused() {
    // A port nobody listens on: one that was just given up.
    let (l, addr) = listener();
    drop(l);
    let e = TcpStream::connect(addr).expect_err("nobody listens");
    assert_eq!(e.kind(), ErrorKind::ConnectionRefused, "{e}");
    let e = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect_err("nobody listens");
    assert_eq!(e.kind(), ErrorKind::ConnectionRefused, "{e}");
    ok("a connection to a port nobody listens on is refused, waiting or not");
}

fn timeouts_and_nonblocking() {
    let (l, addr) = listener();
    l.set_nonblocking(true).unwrap();
    let e = l.accept().expect_err("nobody connected");
    assert_eq!(e.kind(), ErrorKind::WouldBlock);
    let mut c = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    let (mut s, _) = loop {
        match l.accept() {
            Ok(pair) => break pair,
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::yield_now(),
            Err(e) => panic!("accept: {e}"),
        }
    };
    c.set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let start = Instant::now();
    let e = c.read(&mut [0u8; 8]).expect_err("nothing was sent");
    assert!(
        matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
        "{e}"
    );
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_millis(100) && waited < Duration::from_secs(2),
        "{waited:?}"
    );
    c.set_nonblocking(true).unwrap();
    let e = c.read(&mut [0u8; 8]).expect_err("nothing was sent");
    assert_eq!(e.kind(), ErrorKind::WouldBlock);
    // A writer nobody reads from fills up and says so instead of waiting.
    let chunk = [0u8; 65536];
    let mut filled = 0usize;
    loop {
        match c.write(&chunk) {
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) => panic!("write: {e}"),
        }
        assert!(filled < 64 << 20, "a socket holds a bounded amount");
    }
    assert!(filled >= 65536, "{filled}");
    // And the reader gets all of it.
    c.set_nonblocking(false).unwrap();
    c.shutdown(Shutdown::Write).unwrap();
    let mut got = 0usize;
    let mut buf = [0u8; 65536];
    loop {
        match s.read(&mut buf).expect("read") {
            0 => break,
            n => got += n,
        }
    }
    assert_eq!(got, filled);
    ok("accept, read and write say when they would wait; a read gives up after its time");

    c.set_nodelay(true).unwrap();
    assert!(c.nodelay().unwrap());
    c.set_nodelay(false).unwrap();
    assert!(!c.nodelay().unwrap());
    assert!(c.take_error().unwrap().is_none());
    ok("socket options are kept");
}

fn reset_and_pipe() {
    let (l, addr) = listener();
    let mut c = TcpStream::connect(addr).expect("connect");
    let (s, _) = l.accept().expect("accept");
    c.write_all(b"never read").unwrap();
    // Wait for it to arrive, then close without reading it.
    thread::sleep(Duration::from_millis(50));
    drop(s);
    let mut buf = [0u8; 8];
    let e = match c.read(&mut buf) {
        Err(e) => e,
        Ok(n) => panic!("read {n} bytes from a peer that reset"),
    };
    assert_eq!(e.kind(), ErrorKind::ConnectionReset, "{e}");
    let e = c.write(b"x").expect_err("the connection is gone");
    assert_eq!(e.kind(), ErrorKind::BrokenPipe, "{e}");
    ok("a peer that closes with data unread resets the connection; writing then fails");
}

fn many_connections() {
    let (l, addr) = listener();
    let server = thread::spawn(move || {
        for _ in 0..300 {
            let (mut s, _) = l.accept().expect("accept");
            let mut b = [0u8; 4];
            s.read_exact(&mut b).expect("read");
            s.write_all(&b).expect("write");
        }
    });
    // One after another: three hundred connections opened and closed.
    for i in 0..200u32 {
        let mut c = TcpStream::connect(addr).expect("connect");
        c.write_all(&i.to_le_bytes()).unwrap();
        let mut b = [0u8; 4];
        c.read_exact(&mut b).unwrap();
        assert_eq!(u32::from_le_bytes(b), i);
    }
    // And a hundred at once, more than the listener queues.
    let clients: Vec<_> = (0..100u32)
        .map(|i| {
            thread::spawn(move || {
                let mut c = TcpStream::connect(addr).expect("connect");
                c.write_all(&i.to_le_bytes()).unwrap();
                let mut b = [0u8; 4];
                c.read_exact(&mut b).unwrap();
                assert_eq!(u32::from_le_bytes(b), i);
            })
        })
        .collect();
    for c in clients {
        c.join().unwrap();
    }
    server.join().unwrap();
    ok("three hundred connections, a hundred of them at once, each answered");
}

fn udp() {
    let a = UdpSocket::bind("127.0.0.1:0").expect("bind");
    let b = UdpSocket::bind("127.0.0.1:0").expect("bind");
    let (addr_a, addr_b) = (a.local_addr().unwrap(), b.local_addr().unwrap());
    assert_eq!(a.send_to(b"ping", addr_b).unwrap(), 4);
    let mut buf = [0u8; 64];
    let (n, from) = b.recv_from(&mut buf).unwrap();
    assert_eq!((&buf[..n], from), (&b"ping"[..], addr_a));
    // Datagrams keep their edges: two sent are two received, and one
    // longer than the room given is cut, not carried over.
    b.send_to(&[1u8; 100], addr_a).unwrap();
    b.send_to(&[2u8; 10], addr_a).unwrap();
    let (n, _) = a.recv_from(&mut buf[..40]).unwrap();
    assert_eq!(n, 40);
    let (n, _) = a.recv_from(&mut buf).unwrap();
    assert_eq!((n, buf[0]), (10, 2));
    // Connected: only the peer is heard.
    a.connect(addr_b).unwrap();
    let c = UdpSocket::bind("127.0.0.1:0").unwrap();
    c.send_to(b"stranger", addr_a).unwrap();
    b.send_to(b"peer", addr_a).unwrap();
    let n = a.recv(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"peer");
    a.send(b"back").unwrap();
    let (n, from) = b.recv_from(&mut buf).unwrap();
    assert_eq!((&buf[..n], from), (&b"back"[..], addr_a));
    a.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    assert!(
        a.recv(&mut buf).is_err(),
        "the stranger's datagram was not kept"
    );
    let e = UdpSocket::bind(addr_b).expect_err("the port is taken");
    assert_eq!(e.kind(), ErrorKind::AddrInUse);
    // The largest datagram the loopback takes.
    let big = pattern(60_000, 9);
    let mut room = vec![0u8; 65536];
    c.send_to(&big, addr_b).unwrap();
    let (n, _) = b.recv_from(&mut room).unwrap();
    assert!(room[..n] == big[..]);
    ok("datagrams keep their edges, a connected socket hears only its peer");
}

/// A UDP socket bound to `port` of the loopback after asking with
/// `SO_REUSEADDR` to share it, when `reuse`.
fn udp_on(port: u16, reuse: bool) -> std::io::Result<UdpSocket> {
    use std::os::fd::FromRawFd;
    unsafe extern "C" {
        fn socket(domain: i32, kind: i32, protocol: i32) -> i32;
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const i32, len: u32) -> i32;
        fn bind(fd: i32, addr: *const u8, len: u32) -> i32;
    }
    const AF_INET: i32 = 2;
    const SOCK_DGRAM: i32 = 2;
    const SOL_SOCKET: i32 = 1;
    const SO_REUSEADDR: i32 = 2;
    // SAFETY: plain calls with arguments that outlive them.
    let fd = unsafe { socket(AF_INET, SOCK_DGRAM, 0) };
    assert!(fd >= 0);
    // SAFETY: `fd` is a socket nobody else owns.
    let sock = unsafe { UdpSocket::from_raw_fd(fd) };
    let on = 1i32;
    // SAFETY: `on` is four bytes that live through the call.
    if reuse && unsafe { setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &on, 4) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // `struct sockaddr_in` for 127.0.0.1:port.
    let mut name = [0u8; 16];
    name[..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
    name[2..4].copy_from_slice(&port.to_be_bytes());
    name[4..8].copy_from_slice(&[127, 0, 0, 1]);
    // SAFETY: `name` is the 16 bytes the length says.
    if unsafe { bind(fd, name.as_ptr(), 16) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(sock)
}

/// What iperf3 does to accept a UDP test: the socket that heard the
/// client connects to it, and a new one takes the port for the next
/// client. Each datagram goes to the socket connected to its sender, the
/// rest to the one that is not connected.
fn udp_shared_port() {
    let first = udp_on(0, true).expect("bind");
    let port = first.local_addr().unwrap().port();
    let one = UdpSocket::bind("127.0.0.1:0").unwrap();
    one.send_to(b"hello", ("127.0.0.1", port)).unwrap();
    let mut buf = [0u8; 16];
    let (_, from) = first.recv_from(&mut buf).unwrap();
    first.connect(from).unwrap();
    let e = udp_on(port, false).expect_err("a socket that did not ask shares no port");
    assert_eq!(e.kind(), ErrorKind::AddrInUse);
    let next = udp_on(port, true).expect("the port is shared with who asks");
    let two = UdpSocket::bind("127.0.0.1:0").unwrap();
    two.send_to(b"two", ("127.0.0.1", port)).unwrap();
    one.send_to(b"one", ("127.0.0.1", port)).unwrap();
    let (n, from) = next.recv_from(&mut buf).unwrap();
    assert_eq!((&buf[..n], from), (&b"two"[..], two.local_addr().unwrap()));
    let n = first.recv(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"one");
    first.send(b"reply").unwrap();
    let n = one.recv(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"reply");
    // Once both are gone the port is free for anyone.
    drop((first, next));
    udp_on(port, false).expect("the port was given back");
    ok("UDP sockets that ask share a port, each datagram to the one connected to its sender");
}

fn ipv6_names_for_ipv4() {
    let l = TcpListener::bind("[::]:0").expect("bind to any, written as IPv6");
    let port = l.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let mut peers = Vec::new();
        for _ in 0..2 {
            let (mut s, peer) = l.accept().expect("accept");
            s.write_all(b"6").unwrap();
            peers.push(peer);
        }
        peers
    });
    for target in [format!("127.0.0.1:{port}"), format!("[::1]:{port}")] {
        let mut c = TcpStream::connect(&target).unwrap_or_else(|e| panic!("{target}: {e}"));
        let mut b = [0u8; 1];
        c.read_exact(&mut b).unwrap();
    }
    let peers = server.join().unwrap();
    assert!(peers.iter().all(|p| p.is_ipv6()), "{peers:?}");
    let e =
        TcpStream::connect("[2001:db8::1]:80").expect_err("there is no IPv6 beyond this machine");
    assert_eq!(e.raw_os_error(), Some(101), "{e}");
    ok("an IPv6 socket listens for IPv4, and says there is no way to an IPv6 address");
}

/// What a server does that opens one socket per family: the IPv6 one
/// asks for IPv6 alone, and then the IPv4 one takes the same port.
fn a_socket_per_family() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    unsafe extern "C" {
        fn socket(domain: i32, kind: i32, protocol: i32) -> i32;
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const i32, len: u32) -> i32;
        fn bind(fd: i32, addr: *const u8, len: u32) -> i32;
        fn listen(fd: i32, backlog: i32) -> i32;
    }
    const AF_INET6: i32 = 10;
    const IPPROTO_IPV6: i32 = 41;
    const IPV6_V6ONLY: i32 = 26;
    let (v4, addr) = listener();
    let port = addr.port();
    drop(v4);
    // SAFETY: plain calls with arguments that outlive them.
    let six = unsafe { OwnedFd::from_raw_fd(socket(AF_INET6, 1, 0)) };
    assert!(six.as_raw_fd() >= 0);
    let on = 1i32;
    // SAFETY: `on` is four bytes that live through the call.
    assert_eq!(
        unsafe { setsockopt(six.as_raw_fd(), IPPROTO_IPV6, IPV6_V6ONLY, &on, 4) },
        0
    );
    // `struct sockaddr_in6` for [::]:port.
    let mut name = [0u8; 28];
    name[..2].copy_from_slice(&(AF_INET6 as u16).to_ne_bytes());
    name[2..4].copy_from_slice(&port.to_be_bytes());
    // SAFETY: `name` is the 28 bytes the length says.
    assert_eq!(unsafe { bind(six.as_raw_fd(), name.as_ptr(), 28) }, 0);
    // SAFETY: a descriptor and a number.
    assert_eq!(unsafe { listen(six.as_raw_fd(), 8) }, 0);
    let l = TcpListener::bind(("0.0.0.0", port)).expect("the IPv4 port is not the IPv6 one");
    let mut c = TcpStream::connect(("127.0.0.1", port)).expect("connect over IPv4");
    let (mut s, _) = l.accept().expect("the IPv4 socket gets the connection");
    s.write_all(b"4").unwrap();
    let mut b = [0u8; 1];
    c.read_exact(&mut b).unwrap();
    // Without the option the two are one port, as before.
    let both = TcpListener::bind("[::]:0").unwrap();
    let port = both.local_addr().unwrap().port();
    let e = TcpListener::bind(("0.0.0.0", port)).expect_err("one port for both families");
    assert_eq!(e.kind(), ErrorKind::AddrInUse);
    ok("an IPv6-only socket leaves the same IPv4 port to another socket");
}

fn bind_rules() {
    let (l, addr) = listener();
    let e = TcpListener::bind(addr).expect_err("somebody listens there");
    assert_eq!(e.kind(), ErrorKind::AddrInUse);
    drop(l);
    // Given up, it can be taken again at once.
    let l = TcpListener::bind(addr).expect("the port is free again");
    drop(l);
    let e = TcpListener::bind("10.255.255.254:0").expect_err("not an address of this machine");
    assert_eq!(e.kind(), ErrorKind::AddrNotAvailable);
    ok("a port is one listener's, is free once given up, and an address must be the machine's");
}

/// `struct epoll_event`: packed on x86_64 only, as Linux defines it.
#[cfg_attr(target_arch = "x86_64", repr(C, packed))]
#[cfg_attr(not(target_arch = "x86_64"), repr(C))]
#[derive(Clone, Copy, Default)]
struct EpollEvent {
    events: u32,
    data: u64,
}

unsafe extern "C" {
    fn epoll_create1(flags: i32) -> i32;
    fn epoll_ctl(ep: i32, op: i32, fd: i32, event: *mut EpollEvent) -> i32;
    fn epoll_wait(ep: i32, events: *mut EpollEvent, max: i32, timeout: i32) -> i32;
}

/// A server as event loops write it: one thread, every socket
/// non-blocking, and epoll saying which one has something.
fn event_loop() {
    use std::os::fd::AsRawFd;
    const EPOLLIN: u32 = 1;
    const EPOLLOUT: u32 = 4;
    const EPOLLRDHUP: u32 = 0x2000;
    let (l, addr) = listener();
    l.set_nonblocking(true).unwrap();
    let ep = unsafe { epoll_create1(0) };
    assert!(ep >= 0);
    let add = |fd: i32, events: u32, data: u64| {
        let mut e = EpollEvent { events, data };
        assert_eq!(unsafe { epoll_ctl(ep, 1, fd, &mut e) }, 0);
    };
    add(l.as_raw_fd(), EPOLLIN, u64::MAX);
    let wait = |timeout: i32| {
        let mut events = [EpollEvent::default(); 16];
        let n = unsafe { epoll_wait(ep, events.as_mut_ptr(), 16, timeout) };
        assert!(n >= 0);
        events[..n as usize].to_vec()
    };
    assert!(wait(0).is_empty(), "nobody connected yet");
    let clients = 20usize;
    let size = 100_000usize;
    let workers: Vec<_> = (0..clients)
        .map(|i| {
            thread::spawn(move || {
                let mut c = TcpStream::connect(addr).expect("connect");
                let data = pattern(size, i as u8);
                c.write_all(&data).unwrap();
                c.shutdown(Shutdown::Write).unwrap();
                let mut back = Vec::new();
                c.read_to_end(&mut back).unwrap();
                assert!(back == data, "client {i}");
            })
        })
        .collect();
    // What each connection still has to send back.
    let mut conns: Vec<Option<(TcpStream, Vec<u8>, bool)>> = Vec::new();
    let mut open = 0usize;
    let mut accepted = 0usize;
    while accepted < clients || open > 0 {
        for e in wait(5000) {
            let (events, data) = (e.events, e.data);
            if data == u64::MAX {
                while let Ok((s, _)) = l.accept() {
                    s.set_nonblocking(true).unwrap();
                    add(
                        s.as_raw_fd(),
                        EPOLLIN | EPOLLOUT | EPOLLRDHUP,
                        conns.len() as u64,
                    );
                    conns.push(Some((s, Vec::new(), false)));
                    accepted += 1;
                    open += 1;
                }
                continue;
            }
            let slot = &mut conns[data as usize];
            let Some((s, pending, done)) = slot else {
                continue;
            };
            if events & (EPOLLIN | EPOLLRDHUP) != 0 {
                let mut buf = [0u8; 16384];
                loop {
                    match s.read(&mut buf) {
                        Ok(0) => {
                            *done = true;
                            break;
                        }
                        Ok(n) => pending.extend_from_slice(&buf[..n]),
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e) => panic!("read: {e}"),
                    }
                }
            }
            while !pending.is_empty() {
                match s.write(pending) {
                    Ok(n) => drop(pending.drain(..n)),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) => panic!("write: {e}"),
                }
            }
            if *done && pending.is_empty() {
                // Closing takes the socket out of the set.
                *slot = None;
                open -= 1;
            }
        }
    }
    for w in workers {
        w.join().unwrap();
    }
    ok("one thread serves twenty connections with epoll");
}

fn with_host(addr: &str, port: u16, quit: bool) {
    let target: SocketAddr = format!("{addr}:{port}").parse().expect("ADDR PORT");
    // Another machine may still be starting: tried again for a while.
    let start = Instant::now();
    let mut c = loop {
        match TcpStream::connect_timeout(&target, Duration::from_secs(10)) {
            Ok(c) => break c,
            Err(e) if start.elapsed() > Duration::from_secs(20) => {
                panic!("connect to the host: {e}")
            }
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    };
    c.write_all(b"jerboa").unwrap();
    let mut b = [0u8; 6];
    c.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"jerboa");
    ok("the host answers over the card");
    let size = 8 << 20;
    let data = pattern(size, 5);
    // How far each direction got, for whoever looks at a run that
    // stopped: which side stopped, and where.
    let sent = Arc::new(AtomicUsize::new(0));
    let received = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let watch = {
        let (sent, received, done) = (sent.clone(), received.clone(), done.clone());
        thread::spawn(move || {
            let mut last = (0, 0);
            let mut still = 0;
            while !done.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(100));
                let now = (
                    sent.load(Ordering::Relaxed),
                    received.load(Ordering::Relaxed),
                );
                still = if now == last { still + 1 } else { 0 };
                last = now;
                if still > 0 && still % 50 == 0 {
                    println!(
                        "note: nothing moved for {} s: {} bytes sent, {} received, of {size}",
                        still / 10,
                        now.0,
                        now.1
                    );
                }
            }
        })
    };
    let mut r = c.try_clone().unwrap();
    let reader = {
        let received = received.clone();
        thread::spawn(move || {
            let mut got = vec![0u8; size];
            let mut at = 0;
            while at < size {
                let n = r.read(&mut got[at..]).expect("read the echo");
                assert!(n > 0, "the echo ended after {at} bytes");
                at += n;
                received.store(at, Ordering::Relaxed);
            }
            got
        })
    };
    let start = Instant::now();
    for piece in data.chunks(64 * 1024) {
        c.write_all(piece).unwrap();
        sent.fetch_add(piece.len(), Ordering::Relaxed);
    }
    let got = reader.join().unwrap();
    done.store(true, Ordering::Relaxed);
    watch.join().unwrap();
    assert!(got == data, "what came back is what was sent");
    println!("note: 8 MiB there and back in {:?}", start.elapsed());
    ok("eight megabytes go to the host and come back intact");
    drop(c);
    for i in 0..50u32 {
        let mut c = TcpStream::connect(target).expect("connect again");
        c.write_all(&i.to_le_bytes()).unwrap();
        let mut b = [0u8; 4];
        c.read_exact(&mut b).unwrap();
        assert_eq!(u32::from_le_bytes(b), i);
    }
    ok("fifty connections to the host, one after another");
    let u = UdpSocket::bind("0.0.0.0:0").unwrap();
    u.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    for len in [1usize, 512, 1400] {
        let data = pattern(len, len as u8);
        u.send_to(&data, target).unwrap();
        let mut buf = [0u8; 2048];
        let (n, from) = u.recv_from(&mut buf).expect("the datagram comes back");
        assert_eq!(from, target);
        assert!(buf[..n] == data[..]);
    }
    ok("datagrams go to the host and come back");
    if std::env::var_os("NET_JUMBO").is_some() {
        // 8972: the most an MTU of 9000 carries in one datagram.
        for len in [2100usize, 4000, 8972] {
            let data = pattern(len, len as u8);
            u.send_to(&data, target).unwrap();
            let mut buf = vec![0u8; 9000];
            let (n, from) = u.recv_from(&mut buf).expect("the datagram comes back");
            assert_eq!(from, target);
            assert!(buf[..n] == data[..], "{len} bytes came back as {n}");
        }
        ok("datagrams of a jumbo frame go to the host and come back");
    }
    if let Ok(servers) = std::env::var("EXPECT_DNS") {
        // What a resolver reads to know whom to ask.
        let conf = std::fs::read_to_string("/etc/resolv.conf").expect("/etc/resolv.conf");
        assert_eq!(conf, format!("nameserver {servers}\n"));
        let meta = std::fs::metadata("/etc/resolv.conf").unwrap();
        assert_eq!(meta.len(), conf.len() as u64);
        assert!(meta.permissions().readonly());
        ok("the name servers are the ones the host gave");
    }
    // `localhost` without a name server: from /etc/hosts, at once.
    let hosts = std::fs::read_to_string("/etc/hosts").expect("/etc/hosts");
    assert!(hosts.starts_with("127.0.0.1\tlocalhost\n"), "{hosts:?}");
    let start = Instant::now();
    let found: Vec<_> = std::net::ToSocketAddrs::to_socket_addrs(&("localhost", 80))
        .expect("localhost")
        .collect();
    assert!(
        found
            .iter()
            .any(|a| a.ip() == std::net::Ipv4Addr::LOCALHOST)
    );
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    ok("localhost is found in /etc/hosts at once");
    if quit {
        let mut c = TcpStream::connect(target).expect("connect to say quit");
        c.write_all(b"quit").unwrap();
        let mut end = Vec::new();
        c.read_to_end(&mut end).expect("the service ends");
        assert_eq!(end, b"bye");
    }
}

fn echo(port: u16) {
    let l = TcpListener::bind(("0.0.0.0", port)).expect("bind");
    let u = UdpSocket::bind(("0.0.0.0", port)).expect("bind the datagrams");
    println!("listening on {port}");
    thread::spawn(move || {
        let mut buf = vec![0u8; 65536];
        while let Ok((n, from)) = u.recv_from(&mut buf) {
            let _ = u.send_to(&buf[..n], from);
        }
    });
    let mut served = 0u32;
    for s in l.incoming() {
        let mut s = s.expect("accept");
        let mut first = [0u8; 4];
        let n = s.read(&mut first).expect("read");
        if &first[..n] == b"quit" {
            s.write_all(b"bye").expect("write");
            break;
        }
        served += 1;
        thread::spawn(move || {
            let mut buf = vec![0u8; 65536];
            let mut n = n;
            buf[..n].copy_from_slice(&first[..n]);
            while n != 0 && s.write_all(&buf[..n]).is_ok() {
                n = s.read(&mut buf).unwrap_or(0);
            }
        });
    }
    println!("echoed {served} connections");
}

fn serve(port: u16) {
    let l = TcpListener::bind(("0.0.0.0", port)).expect("bind");
    println!("listening on {port}");
    let (mut s, peer) = l.accept().expect("accept");
    println!("connection from {}", peer.ip());
    let mut buf = vec![0u8; 65536];
    let mut total = 0usize;
    loop {
        match s.read(&mut buf).expect("read") {
            0 => break,
            n => {
                s.write_all(&buf[..n]).expect("write");
                total += n;
            }
        }
    }
    println!("echoed {total} bytes");
    ok("a connection from outside is accepted and answered");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("host") => {
            let quit = args.get(4).is_some_and(|a| a == "quit");
            with_host(&args[2], args[3].parse().expect("PORT"), quit);
        }
        Some("echo") => echo(args[2].parse().expect("PORT")),
        Some("serve") => serve(args[2].parse().expect("PORT")),
        _ => {
            echo_small();
            refused();
            megabytes(8);
            timeouts_and_nonblocking();
            reset_and_pipe();
            many_connections();
            event_loop();
            udp();
            udp_shared_port();
            ipv6_names_for_ipv4();
            a_socket_per_family();
            bind_rules();
        }
    }
    println!("net: ok");
}
