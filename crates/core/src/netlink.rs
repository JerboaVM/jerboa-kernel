//! Route netlink, the part programs read: what interfaces the machine
//! has, their addresses and its routes.
//!
//! A program asks with a message on an `AF_NETLINK` socket and reads the
//! answer from it. This is how Go's `net.Interfaces` and
//! `net.InterfaceAddrs`, glibc's and musl's `getifaddrs` and
//! `if_nameindex` find the machine's addresses; a server that lists them
//! before it listens stops without them. Nothing is changed through it:
//! a request to add or remove anything is `EPERM`, as for a process
//! without `CAP_NET_ADMIN`.
//!
//! The requests come from the program and are read with care: a message
//! is its header's length long, inside what was sent, or it ends the
//! batch with an error for the program.

use alloc::string::String;
use alloc::vec::Vec;

pub const AF_NETLINK: u16 = 16;
pub const NETLINK_ROUTE: u32 = 0;

const HEADER: usize = 16;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;

const NLM_F_REQUEST: u16 = 1;
const NLM_F_MULTI: u16 = 2;
const NLM_F_ACK: u16 = 4;
const NLM_F_DUMP: u16 = 0x300;

const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
const RTM_GETADDR: u16 = 22;
const RTM_NEWROUTE: u16 = 24;
const RTM_GETROUTE: u16 = 26;
/// The route family's messages; past it, other families this does not
/// speak.
const RTM_MAX: u16 = 127;

const AF_UNSPEC: u8 = 0;
const AF_INET: u8 = 2;

const ARPHRD_ETHER: u16 = 1;
const ARPHRD_LOOPBACK: u16 = 772;

const IFF_UP: u32 = 0x1;
const IFF_BROADCAST: u32 = 0x2;
const IFF_LOOPBACK: u32 = 0x8;
const IFF_RUNNING: u32 = 0x40;
const IFF_MULTICAST: u32 = 0x1000;
const IFF_LOWER_UP: u32 = 0x1_0000;

const IFLA_ADDRESS: u16 = 1;
const IFLA_BROADCAST: u16 = 2;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;
const IFLA_TXQLEN: u16 = 13;
const IFLA_OPERSTATE: u16 = 16;
/// `IF_OPER_UP`.
const OPER_UP: u8 = 6;

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_LABEL: u16 = 3;
const IFA_BROADCAST: u16 = 4;
const IFA_F_PERMANENT: u8 = 0x80;

const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PREFSRC: u16 = 7;
const RTA_TABLE: u16 = 15;
const RT_TABLE_MAIN: u8 = 254;
const RTPROT_KERNEL: u8 = 2;
const RTPROT_BOOT: u8 = 3;
const RT_SCOPE_UNIVERSE: u8 = 0;
const RT_SCOPE_LINK: u8 = 253;
const RT_SCOPE_HOST: u8 = 254;
const RTN_UNICAST: u8 = 1;

const EPERM: i32 = 1;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const EOPNOTSUPP: i32 = 95;

/// An interface as the program is told about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// From 1; the loopback is 1.
    pub index: u32,
    pub name: String,
    /// None for the loopback.
    pub mac: Option<[u8; 6]>,
    pub mtu: u32,
    pub addr: [u8; 4],
    pub prefix: u8,
    pub gateway: Option<[u8; 4]>,
}

impl Link {
    fn loopback(&self) -> bool {
        self.mac.is_none()
    }

    fn mask(&self) -> u32 {
        match self.prefix {
            0 => 0,
            p => u32::MAX << (32 - u32::from(p.min(32))),
        }
    }
}

/// A message being written: the header first, its length at the end.
struct Out {
    bytes: Vec<u8>,
}

impl Out {
    fn new(kind: u16, flags: u16, seq: u32, pid: u32) -> Out {
        let mut bytes = Vec::with_capacity(128);
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&kind.to_le_bytes());
        bytes.extend_from_slice(&flags.to_le_bytes());
        bytes.extend_from_slice(&seq.to_le_bytes());
        bytes.extend_from_slice(&pid.to_le_bytes());
        Out { bytes }
    }

    fn put(&mut self, b: &[u8]) -> &mut Out {
        self.bytes.extend_from_slice(b);
        self
    }

    fn attr(&mut self, kind: u16, value: &[u8]) -> &mut Out {
        let len = 4 + value.len();
        self.bytes.extend_from_slice(&(len as u16).to_le_bytes());
        self.bytes.extend_from_slice(&kind.to_le_bytes());
        self.bytes.extend_from_slice(value);
        self.align();
        self
    }

    fn align(&mut self) {
        while !self.bytes.len().is_multiple_of(4) {
            self.bytes.push(0);
        }
    }

    fn done(mut self) -> Vec<u8> {
        self.align();
        let len = self.bytes.len() as u32;
        self.bytes[..4].copy_from_slice(&len.to_le_bytes());
        self.bytes
    }
}

fn name(link: &Link) -> Vec<u8> {
    let mut n = Vec::from(link.name.as_bytes());
    n.push(0);
    n
}

fn new_link(link: &Link, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
    let mut m = Out::new(RTM_NEWLINK, flags, seq, pid);
    let (kind, iff) = if link.loopback() {
        (ARPHRD_LOOPBACK, IFF_LOOPBACK)
    } else {
        (ARPHRD_ETHER, IFF_BROADCAST | IFF_MULTICAST)
    };
    let iff = iff | IFF_UP | IFF_RUNNING | IFF_LOWER_UP;
    m.put(&[AF_UNSPEC, 0])
        .put(&kind.to_le_bytes())
        .put(&link.index.to_le_bytes())
        .put(&iff.to_le_bytes())
        .put(&0u32.to_le_bytes());
    let mac = link.mac.unwrap_or([0; 6]);
    let broadcast = if link.loopback() { [0; 6] } else { [0xff; 6] };
    m.attr(IFLA_IFNAME, &name(link))
        .attr(IFLA_MTU, &link.mtu.to_le_bytes())
        .attr(IFLA_TXQLEN, &1000u32.to_le_bytes())
        .attr(IFLA_OPERSTATE, &[OPER_UP])
        .attr(IFLA_ADDRESS, &mac)
        .attr(IFLA_BROADCAST, &broadcast);
    m.done()
}

fn new_addr(link: &Link, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
    let mut m = Out::new(RTM_NEWADDR, flags, seq, pid);
    let scope = if link.loopback() {
        RT_SCOPE_HOST
    } else {
        RT_SCOPE_UNIVERSE
    };
    m.put(&[AF_INET, link.prefix, IFA_F_PERMANENT, scope])
        .put(&link.index.to_le_bytes());
    m.attr(IFA_ADDRESS, &link.addr)
        .attr(IFA_LOCAL, &link.addr)
        .attr(IFA_LABEL, &name(link));
    if !link.loopback() {
        let broadcast = (u32::from_be_bytes(link.addr) | !link.mask()).to_be_bytes();
        m.attr(IFA_BROADCAST, &broadcast);
    }
    m.done()
}

/// The routes of one interface: its network, and the way out of it.
fn new_routes(link: &Link, flags: u16, seq: u32, pid: u32, out: &mut Vec<Vec<u8>>) {
    if link.loopback() {
        return;
    }
    let route = |dst: Option<[u8; 4]>, len: u8, via: Option<[u8; 4]>| {
        let mut m = Out::new(RTM_NEWROUTE, flags, seq, pid);
        let (protocol, scope) = match via {
            Some(_) => (RTPROT_BOOT, RT_SCOPE_UNIVERSE),
            None => (RTPROT_KERNEL, RT_SCOPE_LINK),
        };
        m.put(&[
            AF_INET,
            len,
            0,
            0,
            RT_TABLE_MAIN,
            protocol,
            scope,
            RTN_UNICAST,
        ])
        .put(&0u32.to_le_bytes());
        m.attr(RTA_TABLE, &u32::from(RT_TABLE_MAIN).to_le_bytes());
        if let Some(dst) = dst {
            m.attr(RTA_DST, &dst);
        }
        match via {
            Some(gw) => m.attr(RTA_GATEWAY, &gw),
            None => m.attr(RTA_PREFSRC, &link.addr),
        };
        m.attr(RTA_OIF, &link.index.to_le_bytes());
        m.done()
    };
    if let Some(gw) = link.gateway {
        out.push(route(None, 0, Some(gw)));
    }
    let net = (u32::from_be_bytes(link.addr) & link.mask()).to_be_bytes();
    out.push(route(Some(net), link.prefix, None));
}

fn error(code: i32, request: &[u8], seq: u32, pid: u32) -> Vec<u8> {
    let mut m = Out::new(NLMSG_ERROR, 0, seq, pid);
    m.put(&(-code).to_le_bytes());
    // The header of the request it answers, without its payload.
    m.put(&request[..HEADER]);
    m.done()
}

fn done(seq: u32, pid: u32) -> Vec<u8> {
    let mut m = Out::new(NLMSG_DONE, NLM_F_MULTI, seq, pid);
    m.put(&0i32.to_le_bytes());
    m.done()
}

/// The attribute `want` of a message's attributes, if there.
fn find_attr(mut attrs: &[u8], want: u16) -> Option<&[u8]> {
    while attrs.len() >= 4 {
        let len = usize::from(u16::from_le_bytes([attrs[0], attrs[1]]));
        let kind = u16::from_le_bytes([attrs[2], attrs[3]]) & 0x3fff;
        if len < 4 || len > attrs.len() {
            return None;
        }
        if kind == want {
            return Some(&attrs[4..len]);
        }
        attrs = attrs.get((len + 3) & !3..).unwrap_or(&[]);
    }
    None
}

/// One request: its answers go to `out`.
fn answer_one(m: &[u8], links: &[Link], pid: u32, out: &mut Vec<Vec<u8>>) {
    let kind = u16::from_le_bytes([m[4], m[5]]);
    let flags = u16::from_le_bytes([m[6], m[7]]);
    let seq = u32::from_le_bytes([m[8], m[9], m[10], m[11]]);
    let body = &m[HEADER..];
    // What is not a request, or is the reply of another family, gets no
    // answer, as on Linux.
    if flags & NLM_F_REQUEST == 0 || kind < RTM_NEWLINK {
        return;
    }
    if kind > RTM_MAX {
        out.push(error(EOPNOTSUPP, m, seq, pid));
        return;
    }
    let dump = flags & NLM_F_DUMP == NLM_F_DUMP;
    // Anything but a question changes the machine.
    if (kind - RTM_NEWLINK) % 4 != 2 {
        out.push(error(EPERM, m, seq, pid));
        return;
    }
    let family = body.first().copied().unwrap_or(AF_UNSPEC);
    let inet = family == AF_UNSPEC || family == AF_INET;
    match (kind, dump) {
        (RTM_GETLINK, true) => {
            for link in links {
                out.push(new_link(link, NLM_F_MULTI, seq, pid));
            }
            out.push(done(seq, pid));
        }
        (RTM_GETLINK, false) => {
            // By index, or by the name it carries.
            if body.len() < 16 {
                out.push(error(EINVAL, m, seq, pid));
                return;
            }
            let index = i32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            let by_name = find_attr(&body[16..], IFLA_IFNAME)
                .map(|n| n.split(|&b| b == 0).next().unwrap_or(n));
            let found = links.iter().find(|l| match (index, by_name) {
                (i, _) if i > 0 => l.index == i as u32,
                (_, Some(n)) => l.name.as_bytes() == n,
                _ => false,
            });
            match found {
                Some(link) => out.push(new_link(link, 0, seq, pid)),
                None => {
                    out.push(error(ENODEV, m, seq, pid));
                    return;
                }
            }
            if flags & NLM_F_ACK != 0 {
                out.push(error(0, m, seq, pid));
            }
        }
        (RTM_GETADDR, true) => {
            if inet {
                for link in links {
                    out.push(new_addr(link, NLM_F_MULTI, seq, pid));
                }
            }
            out.push(done(seq, pid));
        }
        (RTM_GETROUTE, true) => {
            if inet {
                for link in links {
                    new_routes(link, NLM_F_MULTI, seq, pid, out);
                }
            }
            out.push(done(seq, pid));
        }
        _ => out.push(error(EOPNOTSUPP, m, seq, pid)),
    }
}

/// Answers what a program sent on a route netlink socket whose port is
/// `pid`: each message of the answer is one datagram for the program to
/// read. A batch that is not whole messages ends with an `EINVAL` for
/// the first that is not.
pub fn answer(sent: &[u8], links: &[Link], pid: u32) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = sent;
    while !rest.is_empty() {
        if rest.len() < HEADER {
            break;
        }
        let len = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        if len < HEADER || len > rest.len() {
            let seq = u32::from_le_bytes([rest[8], rest[9], rest[10], rest[11]]);
            out.push(error(EINVAL, rest, seq, pid));
            break;
        }
        answer_one(&rest[..len], links, pid, &mut out);
        let next = (len + 3) & !3;
        rest = rest.get(next..).unwrap_or(&[]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn links() -> Vec<Link> {
        vec![
            Link {
                index: 1,
                name: "lo".into(),
                mac: None,
                mtu: 65536,
                addr: [127, 0, 0, 1],
                prefix: 8,
                gateway: None,
            },
            Link {
                index: 2,
                name: "eth0".into(),
                mac: Some([0x52, 0x54, 0, 0x12, 0x34, 0x56]),
                mtu: 1500,
                addr: [10, 0, 2, 15],
                prefix: 24,
                gateway: Some([10, 0, 2, 2]),
            },
        ]
    }

    fn request(kind: u16, flags: u16, seq: u32, body: &[u8]) -> Vec<u8> {
        let mut m = Out::new(kind, flags | NLM_F_REQUEST, seq, 0);
        m.put(body);
        m.done()
    }

    struct Msg<'a> {
        kind: u16,
        flags: u16,
        seq: u32,
        pid: u32,
        body: &'a [u8],
    }

    fn parse(m: &[u8]) -> Msg<'_> {
        let len = u32::from_le_bytes(m[..4].try_into().unwrap()) as usize;
        assert_eq!(len, m.len(), "one message per datagram, its length");
        assert_eq!(len % 4, 0);
        Msg {
            kind: u16::from_le_bytes([m[4], m[5]]),
            flags: u16::from_le_bytes([m[6], m[7]]),
            seq: u32::from_le_bytes(m[8..12].try_into().unwrap()),
            pid: u32::from_le_bytes(m[12..16].try_into().unwrap()),
            body: &m[16..],
        }
    }

    fn attrs(mut a: &[u8]) -> Vec<(u16, Vec<u8>)> {
        let mut out = Vec::new();
        while a.len() >= 4 {
            let len = usize::from(u16::from_le_bytes([a[0], a[1]]));
            out.push((u16::from_le_bytes([a[2], a[3]]), a[4..len].to_vec()));
            a = &a[((len + 3) & !3).min(a.len())..];
        }
        out
    }

    #[test]
    fn a_dump_of_links_names_every_interface_and_ends() {
        let got = answer(&request(RTM_GETLINK, NLM_F_DUMP, 7, &[0; 16]), &links(), 42);
        assert_eq!(got.len(), 3);
        for (m, (index, name)) in got[..2].iter().zip([(1, "lo\0"), (2, "eth0\0")]) {
            let m = parse(m);
            assert_eq!(
                (m.kind, m.flags, m.seq, m.pid),
                (RTM_NEWLINK, NLM_F_MULTI, 7, 42)
            );
            assert_eq!(i32::from_le_bytes(m.body[4..8].try_into().unwrap()), index);
            let a = attrs(&m.body[16..]);
            assert!(a.contains(&(IFLA_IFNAME, name.as_bytes().to_vec())));
        }
        let lo = parse(&got[0]);
        let flags = u32::from_le_bytes(lo.body[8..12].try_into().unwrap());
        assert_ne!(flags & IFF_LOOPBACK, 0);
        let eth = parse(&got[1]);
        assert!(
            attrs(&eth.body[16..]).contains(&(IFLA_ADDRESS, vec![0x52, 0x54, 0, 0x12, 0x34, 0x56]))
        );
        assert!(attrs(&eth.body[16..]).contains(&(IFLA_MTU, 1500u32.to_le_bytes().to_vec())));
        let end = parse(&got[2]);
        assert_eq!((end.kind, end.seq, end.pid), (NLMSG_DONE, 7, 42));
    }

    #[test]
    fn a_dump_of_addresses_gives_each_with_its_prefix() {
        let got = answer(&request(RTM_GETADDR, NLM_F_DUMP, 1, &[0; 8]), &links(), 9);
        assert_eq!(got.len(), 3);
        let eth = parse(&got[1]);
        assert_eq!(eth.kind, RTM_NEWADDR);
        assert_eq!(&eth.body[..2], &[AF_INET, 24]);
        let a = attrs(&eth.body[8..]);
        assert!(a.contains(&(IFA_LOCAL, vec![10, 0, 2, 15])));
        assert!(a.contains(&(IFA_BROADCAST, vec![10, 0, 2, 255])));
        // Only IPv4: a question about IPv6 gets the end and nothing else.
        let v6 = answer(
            &request(RTM_GETADDR, NLM_F_DUMP, 2, &[10, 0, 0, 0, 0, 0, 0, 0]),
            &links(),
            9,
        );
        assert_eq!(v6.len(), 1);
        assert_eq!(parse(&v6[0]).kind, NLMSG_DONE);
    }

    #[test]
    fn the_routes_are_the_network_and_the_gateway() {
        let got = answer(&request(RTM_GETROUTE, NLM_F_DUMP, 3, &[0; 12]), &links(), 1);
        assert_eq!(got.len(), 3);
        let default = parse(&got[0]);
        assert_eq!(default.body[1], 0, "the default route");
        assert!(attrs(&default.body[12..]).contains(&(RTA_GATEWAY, vec![10, 0, 2, 2])));
        let net = parse(&got[1]);
        assert_eq!(net.body[1], 24);
        assert!(attrs(&net.body[12..]).contains(&(RTA_DST, vec![10, 0, 2, 0])));
    }

    #[test]
    fn one_link_by_index_or_by_name() {
        let mut body = vec![0u8; 16];
        body[4..8].copy_from_slice(&2i32.to_le_bytes());
        let got = answer(&request(RTM_GETLINK, NLM_F_ACK, 5, &body), &links(), 1);
        assert_eq!(got.len(), 2);
        assert_eq!(parse(&got[0]).kind, RTM_NEWLINK);
        let ack = parse(&got[1]);
        assert_eq!(
            (ack.kind, &ack.body[..4]),
            (NLMSG_ERROR, &0i32.to_le_bytes()[..])
        );

        let mut body = vec![0u8; 16];
        body.extend_from_slice(&[8, 0, 3, 0, b'l', b'o', 0, 0]);
        let got = answer(&request(RTM_GETLINK, 0, 6, &body), &links(), 1);
        let m = parse(&got[0]);
        assert_eq!(i32::from_le_bytes(m.body[4..8].try_into().unwrap()), 1);

        let mut body = vec![0u8; 16];
        body[4..8].copy_from_slice(&9i32.to_le_bytes());
        let got = answer(&request(RTM_GETLINK, 0, 6, &body), &links(), 1);
        let e = parse(&got[0]);
        assert_eq!(
            (e.kind, &e.body[..4]),
            (NLMSG_ERROR, &(-ENODEV).to_le_bytes()[..])
        );
    }

    #[test]
    fn nothing_is_changed() {
        for kind in [RTM_NEWLINK, RTM_NEWADDR, RTM_NEWROUTE, RTM_NEWROUTE + 1] {
            let got = answer(&request(kind, NLM_F_ACK, 4, &[0; 16]), &links(), 1);
            let e = parse(&got[0]);
            assert_eq!(
                (e.kind, &e.body[..4]),
                (NLMSG_ERROR, &(-EPERM).to_le_bytes()[..])
            );
            assert_eq!(
                &e.body[4..8],
                &got_header_len(&request(kind, NLM_F_ACK, 4, &[0; 16]))
            );
        }
    }

    fn got_header_len(req: &[u8]) -> [u8; 4] {
        req[..4].try_into().unwrap()
    }

    #[test]
    fn a_batch_is_answered_in_order_and_a_broken_one_stops() {
        let mut batch = request(RTM_GETLINK, NLM_F_DUMP, 1, &[0; 16]);
        batch.extend(request(RTM_GETADDR, NLM_F_DUMP, 2, &[0; 8]));
        let got = answer(&batch, &links(), 1);
        let seqs: Vec<u32> = got.iter().map(|m| parse(m).seq).collect();
        assert_eq!(seqs, [1, 1, 1, 2, 2, 2]);

        let mut broken = request(RTM_GETLINK, NLM_F_DUMP, 1, &[0; 16]);
        broken[..4].copy_from_slice(&1000u32.to_le_bytes());
        let got = answer(&broken, &links(), 1);
        assert_eq!(got.len(), 1);
        assert_eq!(parse(&got[0]).kind, NLMSG_ERROR);
        assert!(answer(&[1, 2, 3], &links(), 1).is_empty());
        assert!(answer(&[], &links(), 1).is_empty());
    }
}
