//! The network: interfaces, addresses and the way a packet finds its
//! socket.
//!
//! One thread receives: it takes packets from the cards and from the
//! loopback, runs the timers of the connections and hands data to
//! sockets. Whoever writes to a socket sends from its own thread. What is
//! read from the wire is parsed in `jk_core::net`, tested on the host;
//! the TCP machine lives there too.
//!
//! IPv4 only, as the control channel configures it: static addresses, no
//! DHCP. Fragments are not reassembled and none are sent.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};

use jk_core::abi::errno::Errno;
use jk_core::control;
use jk_core::net::wire::{
    ARP_LEN, ARP_REPLY, ARP_REQUEST, Arp, BROADCAST, ETH_ARP, ETH_IP4, ETH_LEN, Eth, ICMP_ECHO,
    ICMP_ECHO_REPLY, IP4_LEN, Ip4, Ipv4, Mac, PROTO_ICMP, PROTO_TCP, PROTO_UDP, Sum, Tcp, Udp,
};
use jk_hal::sync::{Once, SpinLock};
use jk_hal::time::now_ns;

use crate::dev::net::{Nic, Packet, Received};
use crate::klog;
use crate::sched::wait::WaitQueue;
use buf::Bytes;

pub mod buf;
pub mod netlink;
pub mod socket;
pub mod tcp;
pub mod udp;
pub mod unix;

pub const ANY: Ip4 = [0, 0, 0, 0];
pub const LOCALHOST: Ip4 = [127, 0, 0, 1];
/// Bytes of headers before a transport's own: Ethernet and IPv4.
pub const L4: usize = ETH_LEN + IP4_LEN;
/// The largest packet the loopback carries.
const LOOP_MTU: usize = 65535;
const SECOND: u64 = 1_000_000_000;
/// How long an address learned from a neighbour is used without asking
/// again.
const NEIGHBOUR_FRESH: u64 = 60 * SECOND;
/// Packets kept for a neighbour whose address is being asked.
const NEIGHBOUR_PENDING: usize = 16;
const ARP_TRIES: u32 = 3;
/// Packets handled from one source before the others get a turn.
const BATCH: usize = 64;

struct Neighbour {
    mac: Option<Mac>,
    /// When it was learned, or last asked for.
    at: u64,
    tries: u32,
    pending: Vec<Packet>,
}

pub struct Iface {
    nic: Arc<Nic>,
    addr: Ip4,
    prefix: u8,
    gateway: Option<Ip4>,
    mtu: usize,
    neighbours: SpinLock<BTreeMap<Ip4, Neighbour>>,
}

impl Iface {
    fn mask(&self) -> u32 {
        if self.prefix == 0 {
            0
        } else {
            u32::MAX << (32 - u32::from(self.prefix.min(32)))
        }
    }

    fn on_link(&self, ip: Ip4) -> bool {
        (u32::from_be_bytes(ip) ^ u32::from_be_bytes(self.addr)) & self.mask() == 0
    }

    fn broadcast(&self) -> Ip4 {
        (u32::from_be_bytes(self.addr) | !self.mask()).to_be_bytes()
    }
}

/// The cards the machine has, in slot order, configured or not.
static NICS: SpinLock<Vec<Arc<Nic>>> = SpinLock::new(Vec::new());
static IFACES: Once<Vec<Iface>> = Once::new();
static DNS: Once<Vec<String>> = Once::new();
static LOOP: SpinLock<VecDeque<Packet>> = SpinLock::new(VecDeque::new());
static PENDING: AtomicBool = AtomicBool::new(false);
static THREAD: WaitQueue = WaitQueue::new();
/// Until when the thread sleeps, for whoever sets an earlier timer.
static SLEEP_UNTIL: AtomicU64 = AtomicU64::new(0);
static IP_ID: AtomicU16 = AtomicU16::new(1);

fn ifaces() -> &'static [Iface] {
    IFACES.get().map_or(&[], |v| v.as_slice())
}

/// The interfaces as route netlink tells a program about them: the
/// loopback first, then each card that has an address, as `ethN`.
pub fn links() -> Vec<jk_core::netlink::Link> {
    let mut links = alloc::vec![jk_core::netlink::Link {
        index: 1,
        name: String::from("lo"),
        mac: None,
        mtu: 65536,
        addr: [127, 0, 0, 1],
        prefix: 8,
        gateway: None,
    }];
    for (i, iface) in ifaces().iter().enumerate() {
        links.push(jk_core::netlink::Link {
            index: i as u32 + 2,
            name: alloc::format!("eth{i}"),
            mac: Some(iface.nic.mac()),
            mtu: iface.mtu as u32,
            addr: iface.addr,
            prefix: iface.prefix,
            gateway: iface.gateway,
        });
    }
    links
}

/// The DNS servers the host named.
pub fn dns() -> &'static [String] {
    DNS.get().map_or(&[], |v| v.as_slice())
}

/// A card was found.
pub fn attach(nic: Arc<Nic>) {
    NICS.lock().push(nic);
}

/// Something for the network thread to look at. Callable from an
/// interrupt.
pub fn wake() {
    PENDING.store(true, Ordering::Release);
    THREAD.wake_all();
}

/// The timer that ends the thread's sleep before the deadline it went
/// to sleep with.
static EARLY: SpinLock<Option<crate::time::TimerKey>> = SpinLock::new(None);

struct Early;

static EARLY_HANDLER: Once<Arc<Early>> = Once::new();

impl crate::time::TimerHandler for Early {
    fn fire(&self) {
        wake();
    }
}

/// A timer of the network is due at `deadline`. If the thread sleeps past
/// it, its sleep is shortened: it is not woken now, which with the thread
/// on another CPU would cost an interrupt for every segment sent.
pub fn timer_at(deadline: u64) {
    if deadline >= SLEEP_UNTIL.load(Ordering::SeqCst) {
        return;
    }
    let mut early = EARLY.lock();
    // Looked at again under the lock: another sender may have shortened
    // the sleep further, or the thread may be up.
    if deadline >= SLEEP_UNTIL.load(Ordering::SeqCst) {
        return;
    }
    SLEEP_UNTIL.store(deadline, Ordering::SeqCst);
    if let Some(key) = early.take() {
        crate::time::cancel(key);
    }
    *early = Some(crate::time::add_call(
        deadline,
        EARLY_HANDLER.call_once(|| Arc::new(Early)).clone(),
    ));
}

/// Prints what each card has done, for the state dump.
pub fn dump() {
    for iface in ifaces() {
        let c = iface.nic.counts();
        crate::println!(
            "net slot {}: {} packets sent, {} received, {} interrupts, {} notifications to the device",
            iface.nic.slot(),
            c.sent.load(Ordering::Relaxed),
            c.received.load(Ordering::Relaxed),
            c.interrupts.load(Ordering::Relaxed),
            c.notifies.load(Ordering::Relaxed)
        );
    }
}

/// Sets up the interfaces the host described and starts the network.
/// Called once, before the program starts; with no interface there is
/// still the loopback.
pub fn init(nets: &[control::Net], dns: &[String]) {
    let nics = NICS.lock().clone();
    let mut list = Vec::new();
    for net in nets {
        let Some(nic) = nics.iter().find(|n| n.mac() == net.mac) else {
            klog!(
                "net: no card with address {:02x?} for {}.{}.{}.{}",
                net.mac,
                net.addr[0],
                net.addr[1],
                net.addr[2],
                net.addr[3]
            );
            continue;
        };
        let mtu = if net.mtu == 0 {
            1500
        } else {
            usize::from(net.mtu).clamp(576, nic.mtu_max())
        };
        klog!(
            "net: {}.{}.{}.{}/{} on slot {}, mtu {mtu}{}{}",
            net.addr[0],
            net.addr[1],
            net.addr[2],
            net.addr[3],
            net.prefix,
            nic.slot(),
            if nic.checksums() {
                ", checksums by the device"
            } else {
                ""
            },
            if nic.segments() {
                ", segments cut by the device"
            } else {
                ""
            },
        );
        list.push(Iface {
            nic: nic.clone(),
            addr: net.addr,
            prefix: net.prefix,
            gateway: (net.gateway != ANY).then_some(net.gateway),
            mtu,
            neighbours: SpinLock::new(BTreeMap::new()),
        });
    }
    IFACES.call_once(|| list);
    DNS.call_once(|| dns.to_vec());
    let started = crate::sched::spawn(
        crate::sched::Spawn {
            name: "net",
            process: None,
            tls: None,
            inherit: false,
        },
        run,
    );
    assert!(started.is_some(), "no memory for the network thread");
    for (i, iface) in ifaces().iter().enumerate() {
        // Whoever had this address before is told where it is now.
        send_arp(i, ARP_REQUEST, BROADCAST, iface.addr);
        if let Some(gateway) = iface.gateway {
            ask(i, gateway);
        }
    }
}

/// Asks for `hop`'s address before anything is sent to it. Done for the
/// gateway when the card comes up: the request is aimed at the gateway,
/// the one ARP message every stack learns the sender from (the
/// announcement above is ignored by most). A host that tried to reach this
/// machine while its card was still coming up got no answer and may only
/// ask again a second later: Spark's user network does, and the first
/// connection to a published port waited that second.
fn ask(index: usize, hop: Ip4) {
    let fresh = {
        let mut table = ifaces()[index].neighbours.lock();
        let fresh = !table.contains_key(&hop);
        if fresh {
            table.insert(
                hop,
                Neighbour {
                    mac: None,
                    at: now_ns(),
                    tries: 1,
                    pending: Vec::new(),
                },
            );
        }
        fresh
    };
    if fresh {
        send_arp(index, ARP_REQUEST, BROADCAST, hop);
    }
}

/// Whether `ip` is an address of this machine.
pub fn is_local(ip: Ip4) -> bool {
    ip[0] == 127 || ifaces().iter().any(|i| i.addr == ip)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Loop,
    Iface(usize),
}

/// How to reach an address.
#[derive(Clone, Copy)]
pub struct Route {
    pub via: Via,
    /// The address packets leave from.
    pub src: Ip4,
    pub mtu: usize,
    /// Whoever carries the packets cuts TCP segments to size.
    pub segments: bool,
    pub ttl: u8,
    pub tos: u8,
}

/// The time to live of a packet whose socket asks for no other.
pub const TTL: u8 = 64;

/// The way to `dst`, from `src` if the socket is bound to an address.
pub fn route(dst: Ip4, src: Ip4) -> Result<Route, Errno> {
    if dst == ANY || is_local(dst) {
        // As on Linux, "any" as a destination is this machine.
        let dst = if dst == ANY { LOCALHOST } else { dst };
        return Ok(Route {
            via: Via::Loop,
            src: if src == ANY { dst } else { src },
            mtu: LOOP_MTU,
            segments: false,
            ttl: TTL,
            tos: 0,
        });
    }
    let list = ifaces();
    let found = list
        .iter()
        .position(|i| i.on_link(dst))
        .or_else(|| list.iter().position(|i| i.gateway.is_some()))
        .or_else(|| (dst == [255; 4] && !list.is_empty()).then_some(0));
    let Some(index) = found else {
        return Err(Errno::ENETUNREACH);
    };
    let iface = &list[index];
    Ok(Route {
        via: Via::Iface(index),
        src: if src == ANY || src[0] == 127 {
            iface.addr
        } else {
            src
        },
        mtu: iface.mtu,
        segments: iface.nic.segments(),
        ttl: TTL,
        tos: 0,
    })
}

/// The machine's own address that `to` reached on the interface numbered
/// `interface`: `to` itself unless that is everybody's.
pub fn own_address(to: Ip4, interface: u32) -> Ip4 {
    if is_local(to) {
        return to;
    }
    (interface as usize)
        .checked_sub(2)
        .and_then(|card| ifaces().get(card))
        .map_or(LOCALHOST, |iface| iface.addr)
}

/// Whether everybody on a network this machine is on gets what is sent
/// to `ip`.
pub fn is_broadcast(ip: Ip4) -> bool {
    ip == [255; 4] || ifaces().iter().any(|i| i.broadcast() == ip)
}

/// How many packets of data the way out takes now. With none, the TCP
/// sockets that wait are resumed when there is room.
pub fn room(route: &Route) -> usize {
    match route.via {
        Via::Loop => usize::MAX,
        Via::Iface(i) => ifaces()[i].nic.room(),
    }
}

/// Sends an IPv4 packet. `p.head` has room for the Ethernet and IP
/// headers before the transport's own.
pub fn send_ip(route: &Route, dst: Ip4, proto: u8, mut p: Packet) {
    let total = p.head.len() - ETH_LEN + p.body.len();
    if total > 0xffff {
        return;
    }
    let dst = if dst == ANY { LOCALHOST } else { dst };
    Ipv4 {
        src: route.src,
        dst,
        proto,
        ttl: route.ttl,
        tos: route.tos,
        id: IP_ID.fetch_add(1, Ordering::Relaxed),
        header_len: IP4_LEN,
        total_len: total,
        fragment: false,
    }
    .write(&mut p.head[ETH_LEN..L4]);
    match route.via {
        Via::Loop => {
            LOOP.lock().push_back(p);
            wake();
        }
        Via::Iface(index) => {
            let iface = &ifaces()[index];
            if dst == [255; 4] || dst == iface.broadcast() {
                send_frame(iface, BROADCAST, ETH_IP4, p);
                return;
            }
            let hop = if iface.on_link(dst) {
                dst
            } else if let Some(gateway) = iface.gateway {
                gateway
            } else {
                return;
            };
            resolve(index, hop, p);
        }
    }
}

fn send_frame(iface: &Iface, dst: Mac, kind: u16, mut p: Packet) {
    Eth {
        dst,
        src: iface.nic.mac(),
        kind,
    }
    .write(&mut p.head[..ETH_LEN]);
    iface.nic.transmit(p);
}

fn send_arp(index: usize, op: u16, target_mac: Mac, target_ip: Ip4) {
    let iface = &ifaces()[index];
    let mut head = vec![0u8; ETH_LEN + ARP_LEN];
    Arp {
        op,
        sender_mac: iface.nic.mac(),
        sender_ip: iface.addr,
        target_mac: if op == ARP_REQUEST {
            [0; 6]
        } else {
            target_mac
        },
        target_ip,
    }
    .write(&mut head[ETH_LEN..]);
    let p = Packet {
        head,
        body: Bytes::new(),
        gso: 0,
        csum: None,
    };
    send_frame(iface, target_mac, ETH_ARP, p);
}

/// Sends `p` to the neighbour `hop`, asking for its address first if it
/// is not known.
fn resolve(index: usize, hop: Ip4, p: Packet) {
    let iface = &ifaces()[index];
    let now = now_ns();
    let mut ask = false;
    let ready = {
        let mut table = iface.neighbours.lock();
        let entry = table.entry(hop).or_insert_with(|| {
            ask = true;
            Neighbour {
                mac: None,
                at: now,
                tries: 1,
                pending: Vec::new(),
            }
        });
        match entry.mac {
            Some(mac) => {
                if now - entry.at > NEIGHBOUR_FRESH {
                    // Still used while the answer comes: a neighbour
                    // seldom changes its address.
                    entry.at = now;
                    ask = true;
                }
                Some((mac, p))
            }
            None => {
                if entry.pending.len() < NEIGHBOUR_PENDING {
                    entry.pending.push(p);
                }
                None
            }
        }
    };
    if ask {
        send_arp(index, ARP_REQUEST, BROADCAST, hop);
    }
    if let Some((mac, p)) = ready {
        send_frame(iface, mac, ETH_IP4, p);
    }
}

fn arp_input(index: usize, arp: Arp) {
    let iface = &ifaces()[index];
    if !iface.on_link(arp.sender_ip) || arp.sender_ip == iface.addr {
        return;
    }
    let for_us = arp.target_ip == iface.addr;
    let pending = {
        let mut table = iface.neighbours.lock();
        // Learned from who talks to this machine or from who was asked;
        // not from everything said on the wire.
        let known = table.get_mut(&arp.sender_ip);
        match known {
            Some(entry) => {
                entry.mac = Some(arp.sender_mac);
                entry.at = now_ns();
                entry.tries = 0;
                core::mem::take(&mut entry.pending)
            }
            None if for_us => {
                table.insert(
                    arp.sender_ip,
                    Neighbour {
                        mac: Some(arp.sender_mac),
                        at: now_ns(),
                        tries: 0,
                        pending: Vec::new(),
                    },
                );
                Vec::new()
            }
            None => Vec::new(),
        }
    };
    for p in pending {
        send_frame(iface, arp.sender_mac, ETH_IP4, p);
    }
    if for_us && arp.op == ARP_REQUEST {
        send_arp(index, ARP_REPLY, arp.sender_mac, arp.sender_ip);
    }
}

/// Once a second: asks again for the neighbours that did not answer and
/// gives up on the ones that never do.
fn housekeeping() {
    let now = now_ns();
    for (index, iface) in ifaces().iter().enumerate() {
        iface.nic.refill();
        let mut again = Vec::new();
        iface.neighbours.lock().retain(|ip, n| {
            if n.mac.is_some() || now - n.at < SECOND {
                return true;
            }
            if n.tries >= ARP_TRIES {
                return false;
            }
            n.tries += 1;
            n.at = now;
            again.push(*ip);
            true
        });
        for ip in again {
            send_arp(index, ARP_REQUEST, BROADCAST, ip);
        }
    }
}

/// A frame from a card.
fn input(index: usize, mut r: Received) {
    let mut head = [0u8; 176];
    let n = r.data.peek(&mut head);
    let Some((eth, rest)) = Eth::parse(&head[..n]) else {
        return;
    };
    let iface = &ifaces()[index];
    if eth.dst != iface.nic.mac() && eth.dst != BROADCAST {
        return;
    }
    match eth.kind {
        ETH_ARP => {
            if let Some(arp) = Arp::parse(rest) {
                arp_input(index, arp);
            }
        }
        ETH_IP4 => {
            r.data.advance(ETH_LEN);
            ip_input(Some(index), rest, r.data, r.csum_ok);
        }
        _ => {}
    }
}

/// An IPv4 packet: `head` is its start, `data` all of it.
fn ip_input(from: Option<usize>, head: &[u8], mut data: Bytes, csum_ok: bool) {
    let Some(ip) = Ipv4::header(head, data.len()) else {
        return;
    };
    if ip.fragment {
        return;
    }
    let ours = match from {
        None => true,
        Some(index) => {
            let iface = &ifaces()[index];
            ip.dst == iface.addr || ip.dst == [255; 4] || ip.dst == iface.broadcast()
        }
    };
    if !ours {
        return;
    }
    data.truncate(ip.total_len);
    data.advance(ip.header_len);
    let l4 = &head[ip.header_len..];
    let len = data.len();
    match ip.proto {
        PROTO_TCP => {
            let Some((tcp, rest)) = Tcp::parse(l4) else {
                return;
            };
            let header_len = l4.len() - rest.len();
            if header_len > len {
                return;
            }
            data.advance(header_len);
            if !csum_ok {
                let sum = Sum::new()
                    .pseudo(ip.src, ip.dst, PROTO_TCP, len)
                    .add(&l4[..header_len]);
                if !data.sum(sum).ok() {
                    return;
                }
            }
            tcp::input(ip.src, ip.dst, &tcp, data);
        }
        PROTO_UDP => {
            let Some(udp) = Udp::header(l4, len) else {
                return;
            };
            data.truncate(udp.len);
            data.advance(8);
            if !csum_ok && udp.checksum != 0 {
                let sum = Sum::new()
                    .pseudo(ip.src, ip.dst, PROTO_UDP, udp.len)
                    .add(&l4[..8]);
                if !data.sum(sum).ok() {
                    return;
                }
            }
            // As `links` numbers them: the loopback is the first.
            let index = from.map_or(1, |card| card as u32 + 2);
            udp::input(&ip, index, &udp, data);
        }
        PROTO_ICMP => icmp_input(&ip, data),
        _ => {}
    }
}

/// Answers an echo request: the one ICMP message acted on.
fn icmp_input(ip: &Ipv4, data: Bytes) {
    if data.len() < 8 || data.len() > LOOP_MTU - L4 {
        return;
    }
    let mut head = vec![0u8; L4 + data.len()];
    data.peek(&mut head[L4..]);
    let msg = &mut head[L4..];
    if msg[0] != ICMP_ECHO || !Sum::new().add(msg).ok() {
        return;
    }
    msg[0] = ICMP_ECHO_REPLY;
    msg[2] = 0;
    msg[3] = 0;
    let sum = Sum::new().add(msg).finish();
    msg[2..4].copy_from_slice(&sum.to_be_bytes());
    let Ok(route) = route(ip.src, ip.dst) else {
        return;
    };
    if head.len() - ETH_LEN > route.mtu {
        return;
    }
    let p = Packet {
        head,
        body: Bytes::new(),
        gso: 0,
        csum: None,
    };
    send_ip(&route, ip.src, PROTO_ICMP, p);
}

fn run() {
    let mut batch: Vec<Received> = Vec::with_capacity(BATCH);
    let mut tick = now_ns() + SECOND;
    let mut again = false;
    loop {
        let mut busy = false;
        for (index, iface) in ifaces().iter().enumerate() {
            iface.nic.receive(BATCH, &mut batch);
            if !batch.is_empty() {
                busy = true;
                for r in batch.drain(..) {
                    input(index, r);
                }
                iface.nic.refill();
            }
            if iface.nic.service() {
                tcp::resume();
            }
        }
        for _ in 0..BATCH {
            let Some(p) = LOOP.lock().pop_front() else {
                break;
            };
            busy = true;
            // What this machine sent itself was never on a wire: its
            // checksums are not computed and not looked at.
            let mut data = Bytes::new();
            let Some(chunks) = loop_copy(&p.head[ETH_LEN..]) else {
                continue;
            };
            data.append(chunks);
            data.append(p.body);
            ip_input(None, &p.head[ETH_LEN..], data, true);
        }
        let now = now_ns();
        tcp::timers(now);
        if now >= tick {
            housekeeping();
            tick = now + SECOND;
        }
        if busy {
            // Whoever was woken for what arrived does not wait for the
            // rest of it. Not after one round with work, though: most
            // often the next one finds nothing, the thread sleeps and
            // who it woke runs here, with no other CPU disturbed.
            if again {
                crate::sched::share();
            }
            again = true;
            continue;
        }
        again = false;
        // The sleep is announced before the timers are read: whoever sets
        // an earlier one meanwhile either is seen here or sees the sleep
        // and shortens it.
        SLEEP_UNTIL.store(tick, Ordering::SeqCst);
        timer_at(tcp::next_timer());
        THREAD.wait(Some(tick), false, || {
            PENDING.swap(false, Ordering::AcqRel)
                || !LOOP.lock().is_empty()
                || ifaces().iter().any(|i| i.nic.arm())
        });
        SLEEP_UNTIL.store(0, Ordering::SeqCst);
        if let Some(key) = EARLY.lock().take() {
            crate::time::cancel(key);
        }
    }
}

/// The headers of a packet for the loopback, in pages like the rest.
fn loop_copy(head: &[u8]) -> Option<Bytes> {
    let mut out = Bytes::new();
    for piece in head.chunks(jk_hal::addr::PAGE_SIZE) {
        out.push(buf::Chunk::copy_of(piece)?);
    }
    Some(out)
}
