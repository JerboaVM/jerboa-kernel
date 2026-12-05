//! The other side of the network tests, on the host: a service that
//! sends back what it is sent, and a client that checks a guest does the
//! same.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// What a test asks of the network.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Net {
    /// No card.
    None,
    /// A card, and a service on the host that echoes TCP and UDP: `{port}`
    /// in the test's arguments is where, `{host}` the address it has for
    /// the guest.
    Echo,
    /// A card, and a port of the guest reachable from the host, which
    /// connects to it and checks that what it sends comes back.
    Serve(u16),
}

/// How a VM's card is set up.
#[derive(Clone, Copy)]
pub struct Card {
    /// A port of the host that leads to a port of the guest.
    pub forward: Option<(u16, u16)>,
}

/// The guest's addresses on QEMU's user network.
pub const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
pub const GUEST_IP: [u8; 4] = [10, 0, 2, 15];
pub const GATEWAY: [u8; 4] = [10, 0, 2, 2];
pub const DNS: &str = "10.0.2.3";

/// Starts the echo service on a port of the loopback and returns the
/// port. Its threads end with the process.
pub fn echo() -> Result<u16, String> {
    for _ in 0..50 {
        let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| format!("echo: {e}"))?;
        let port = tcp.local_addr().map_err(|e| format!("echo: {e}"))?.port();
        // The same number for both, so a test is told one.
        let Ok(udp) = UdpSocket::bind((Ipv4Addr::LOCALHOST, port)) else {
            continue;
        };
        std::thread::spawn(move || {
            for stream in tcp.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut buf = vec![0u8; 65536];
                    while let Ok(n) = stream.read(&mut buf) {
                        if n == 0 || stream.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, from)) = udp.recv_from(&mut buf) {
                let _ = udp.send_to(&buf[..n], from);
            }
        });
        return Ok(port);
    }
    Err("echo: no port free for both TCP and UDP".into())
}

/// A port of the loopback nobody uses now.
pub fn free_port() -> Result<u16, String> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| format!("no free port: {e}"))
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(13) ^ (i >> 9) as u8)
        .collect()
}

/// Connects to `port` of the loopback until the guest behind it answers,
/// sends it a megabyte and checks it comes back. `done` is set when it
/// did; the thread gives up after `limit`.
pub fn check_served(port: u16, limit: Duration, done: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let start = Instant::now();
        let data = pattern(1 << 20);
        while start.elapsed() < limit {
            // Before the guest listens, the VMM takes the connection and
            // drops it: tried again until an answer comes.
            if attempt(port, &data) {
                done.store(true, Ordering::Release);
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
}

fn attempt(port: u16, data: &[u8]) -> bool {
    let Ok(mut stream) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
    let Ok(mut reader) = stream.try_clone() else {
        return false;
    };
    let want = data.to_vec();
    let check = std::thread::spawn(move || {
        let mut got = vec![0u8; want.len()];
        reader.read_exact(&mut got).is_ok() && got == want
    });
    let sent = stream.write_all(data).is_ok();
    let same = check.join().unwrap_or(false);
    let _ = stream.shutdown(std::net::Shutdown::Both);
    sent && same
}
