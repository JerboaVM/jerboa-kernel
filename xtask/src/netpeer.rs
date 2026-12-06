//! The other side of the network tests, on the host: a service that
//! sends back what it is sent, and a client that checks a guest does the
//! same.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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
    /// A card on a switch of the harness, and a second VM on it that runs
    /// the `net` program with these arguments: `{host}` is its address.
    Peer(&'static [&'static str]),
    /// As `Peer`, on a switch with the jumbo frames of Jerboa's networks
    /// on macOS, which announces itself to Spark as Jerboa's does.
    JumboPeer(&'static [&'static str]),
}

/// A port of the host's loopback that leads to a port of the guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Forward {
    pub udp: bool,
    pub host: u16,
    pub guest: u16,
}

impl Forward {
    /// `HOST:GUEST`, or `HOST:GUEST/udp`.
    pub fn parse(s: &str) -> Result<Forward, String> {
        let (ports, udp) = match s.split_once('/') {
            None | Some((_, "tcp")) => (s.split('/').next().unwrap_or(s), false),
            Some((ports, "udp")) => (ports, true),
            Some((_, other)) => return Err(format!("--forward: {other} is not tcp or udp")),
        };
        let port = |s: &str| s.parse::<u16>().map_err(|e| format!("--forward: {s}: {e}"));
        let (host, guest) = ports
            .split_once(':')
            .ok_or("--forward: expected HOST_PORT:GUEST_PORT[/udp]")?;
        Ok(Forward {
            udp,
            host: port(host)?,
            guest: port(guest)?,
        })
    }

    fn protocol(&self) -> &'static str {
        if self.udp { "udp" } else { "tcp" }
    }

    /// Spark's JSON for it.
    pub fn spark(&self, guest_ip: &str) -> String {
        format!(
            r#"{{"protocol":"{}","host_addr":"127.0.0.1","host_port":{},"guest_addr":"{guest_ip}","guest_port":{}}}"#,
            self.protocol(),
            self.host,
            self.guest
        )
    }

    /// QEMU's `hostfwd`.
    pub fn qemu(&self) -> String {
        format!(
            ",hostfwd={}:127.0.0.1:{}-:{}",
            self.protocol(),
            self.host,
            self.guest
        )
    }
}

/// What a card is plugged into.
#[derive(Clone)]
pub enum Link {
    /// The VMM's user network: the guest is 10.0.2.15 and the host
    /// 10.0.2.2. `forward` is a port of the host that leads to a port of
    /// the guest.
    User { forward: Vec<Forward> },
    /// A switch of the harness, on a socket.
    Switch(PathBuf),
    /// A tap device of the host that somebody else made and set up, by
    /// name: what the daemon gives a VM. QEMU only.
    Tap(String),
}

/// How a VM's card is set up.
#[derive(Clone)]
pub struct Card {
    pub link: Link,
    pub mac: [u8; 6],
    pub ip: [u8; 4],
    pub prefix: u8,
    /// All zeros for a network that leads nowhere else.
    pub gateway: [u8; 4],
    /// What the host tells the guest of the network's MTU.
    pub mtu: u16,
}

impl Card {
    pub fn user(forward: Vec<Forward>) -> Card {
        Card {
            link: Link::User { forward },
            mac: GUEST_MAC,
            ip: GUEST_IP,
            prefix: 24,
            gateway: GATEWAY,
            mtu: 1500,
        }
    }

    /// The card of machine `n` on the switch at `socket`: 10.0.3.n.
    pub fn on_switch(socket: &Path, n: u8) -> Card {
        Card {
            link: Link::Switch(socket.to_path_buf()),
            mac: [0x52, 0x54, 0x00, 0x00, 0x03, n],
            ip: [10, 0, 3, n],
            prefix: 24,
            gateway: [0; 4],
            mtu: 1500,
        }
    }

    /// The card of machine `n` on a switch that carries the jumbo frames
    /// Jerboa's networks on macOS have, and has a gateway as they do,
    /// though nobody answers for it here.
    pub fn on_jumbo_switch(socket: &Path, n: u8) -> Card {
        Card {
            mtu: JUMBO_MTU,
            gateway: JUMBO_GATEWAY,
            ..Card::on_switch(socket, n)
        }
    }

    /// A card on a tap device, from `IFNAME,ADDR/PREFIX[,GATEWAY]`.
    pub fn on_tap(spec: &str) -> Result<Card, String> {
        let bad = || format!("--net-tap {spec:?}: IFNAME,ADDR/PREFIX[,GATEWAY]");
        let ip = |s: &str| s.parse::<Ipv4Addr>().map(|a| a.octets()).map_err(|_| bad());
        let mut parts = spec.split(',');
        let name = parts.next().filter(|n| !n.is_empty()).ok_or_else(bad)?;
        let (addr, prefix) = parts
            .next()
            .and_then(|a| a.split_once('/'))
            .ok_or_else(bad)?;
        let addr = ip(addr)?;
        let prefix = prefix
            .parse::<u8>()
            .ok()
            .filter(|p| *p <= 32)
            .ok_or_else(bad)?;
        let gateway = parts.next().map(ip).transpose()?.unwrap_or([0; 4]);
        Ok(Card {
            link: Link::Tap(name.to_string()),
            // As the daemon derives it: from the address.
            mac: [0x52, 0x54, addr[0], addr[1], addr[2], addr[3]],
            ip: addr,
            prefix,
            gateway,
            mtu: 1500,
        })
    }

    pub fn dns(&self) -> Option<&'static str> {
        matches!(self.link, Link::User { .. }).then_some(DNS)
    }
}

/// A switch for the cards of several VMs: each connects to the socket
/// and sends its frames with their length before them, 32 bits, big
/// end first, as QEMU's `stream` network and Spark's `--net-unix` do. A
/// frame goes to the port its destination was last heard from, or to all
/// the others.
pub struct Switch {
    path: PathBuf,
    asked: Asked,
}

/// The ARP requests a switch saw: (who asked, for whom).
type Asked = Arc<Mutex<HashSet<([u8; 4], [u8; 4])>>>;

/// The MTU of Jerboa's networks on macOS (`netconst.NativeMTU`).
pub const JUMBO_MTU: u16 = 9000;

/// The gateway of the cards on a jumbo switch.
pub const JUMBO_GATEWAY: [u8; 4] = [10, 0, 3, 254];

/// The frame of Jerboa's switch that tells Spark it carries whole TSO
/// frames, so Spark does not cut them into segments of the MTU.
const CAPS_TYPE: u16 = 0x88b5;

fn caps_frame(to: [u8; 6], mtu: u16) -> Vec<u8> {
    let mut f = vec![0u8; 60];
    f[..6].copy_from_slice(&to);
    f[6..12].copy_from_slice(&[0x52, 0x54, 0x00, 0x00, 0x03, 0xfe]);
    f[12..14].copy_from_slice(&CAPS_TYPE.to_be_bytes());
    f[14..18].copy_from_slice(b"JRBC");
    f[18] = 1;
    f[19] = 1;
    f[20..22].copy_from_slice(&mtu.to_be_bytes());
    f
}

impl Switch {
    pub fn start(path: &Path) -> Result<Switch, String> {
        Switch::serve(path, false)
    }

    /// A switch that behaves as Jerboa's does toward Spark: it announces
    /// that it carries whole TSO frames, and so measures what a program
    /// sees there. Only Spark speaks it; QEMU would hand the guest frames
    /// longer than its MTU.
    pub fn start_large(path: &Path) -> Result<Switch, String> {
        Switch::serve(path, true)
    }

    fn serve(path: &Path, large: bool) -> Result<Switch, String> {
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).map_err(|e| format!("{}: {e}", path.display()))?;
        // Spark connects only to a socket nobody else can reach.
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let asked: Asked = Arc::default();
        let heard = asked.clone();
        std::thread::spawn(move || {
            // A port and whether it may be sent frames: on a switch that
            // announces itself, only once the announcement went first,
            // which needs the address its first frame tells.
            type Ports = Vec<Option<(Arc<Mutex<UnixStream>>, bool)>>;
            let ports: Arc<Mutex<Ports>> = Arc::default();
            let learned: Arc<Mutex<HashMap<[u8; 6], usize>>> = Arc::default();
            for stream in listener.incoming().flatten() {
                let Ok(writer) = stream.try_clone() else {
                    continue;
                };
                let me = {
                    let mut ports = ports.lock().unwrap();
                    ports.push(Some((Arc::new(Mutex::new(writer)), !large)));
                    ports.len() - 1
                };
                let (ports, learned, heard) = (ports.clone(), learned.clone(), heard.clone());
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut frame = Vec::new();
                    loop {
                        let mut len = [0u8; 4];
                        if stream.read_exact(&mut len).is_err() {
                            break;
                        }
                        let n = u32::from_be_bytes(len) as usize;
                        // No frame is longer than a card's largest segment.
                        if !(14..=1 << 17).contains(&n) {
                            break;
                        }
                        frame.resize(n, 0);
                        if stream.read_exact(&mut frame).is_err() {
                            break;
                        }
                        let dst: [u8; 6] = frame[..6].try_into().unwrap();
                        let src: [u8; 6] = frame[6..12].try_into().unwrap();
                        let kind = u16::from_be_bytes([frame[12], frame[13]]);
                        if kind == CAPS_TYPE {
                            // Spark's answer to the announcement.
                            continue;
                        }
                        // An ARP request: who asked for whom.
                        if kind == 0x0806 && frame.len() >= 42 && frame[20..22] == [0, 1] {
                            let who: [u8; 4] = frame[28..32].try_into().unwrap();
                            let whom: [u8; 4] = frame[38..42].try_into().unwrap();
                            heard.lock().unwrap().insert((who, whom));
                        }
                        {
                            let mut ports = ports.lock().unwrap();
                            if let Some((port, ready @ false)) = &mut ports[me] {
                                let caps = caps_frame(src, JUMBO_MTU);
                                let mut port = port.lock().unwrap();
                                let _ = port
                                    .write_all(&(caps.len() as u32).to_be_bytes())
                                    .and_then(|()| port.write_all(&caps));
                                *ready = true;
                            }
                        }
                        learned.lock().unwrap().insert(src, me);
                        let known = learned.lock().unwrap().get(&dst).copied();
                        let to: Vec<Arc<Mutex<UnixStream>>> = {
                            let ports = ports.lock().unwrap();
                            let ready = |p: &Option<(Arc<Mutex<UnixStream>>, bool)>| {
                                p.as_ref().filter(|(_, r)| *r).map(|(p, _)| p.clone())
                            };
                            match known {
                                Some(port) if dst[0] & 1 == 0 => {
                                    ready(&ports[port]).into_iter().collect()
                                }
                                _ => ports
                                    .iter()
                                    .enumerate()
                                    .filter(|(i, _)| *i != me)
                                    .filter_map(|(_, p)| ready(p))
                                    .collect(),
                            }
                        };
                        for port in to {
                            let mut port = port.lock().unwrap();
                            // A port that went away drops what is sent it.
                            let _ = port.write_all(&len).and_then(|()| port.write_all(&frame));
                        }
                    }
                    ports.lock().unwrap()[me] = None;
                });
            }
        });
        Ok(Switch {
            path: path.to_path_buf(),
            asked,
        })
    }

    /// Whether the machine at `who` asked the switch for `whom`'s address.
    pub fn asked(&self, who: [u8; 4], whom: [u8; 4]) -> bool {
        self.asked.lock().unwrap().contains(&(who, whom))
    }
}

impl Drop for Switch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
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

#[cfg(test)]
mod tests {
    use super::Forward;

    #[test]
    fn a_forward_is_tcp_unless_it_says_udp() {
        let f = |udp, host, guest| Forward { udp, host, guest };
        assert_eq!(Forward::parse("8080:80"), Ok(f(false, 8080, 80)));
        assert_eq!(Forward::parse("8080:80/tcp"), Ok(f(false, 8080, 80)));
        assert_eq!(Forward::parse("5353:53/udp"), Ok(f(true, 5353, 53)));
        assert!(Forward::parse("5353:53/sctp").is_err());
        assert!(Forward::parse("5353").is_err());
        assert!(Forward::parse("70000:53").is_err());
    }
}
