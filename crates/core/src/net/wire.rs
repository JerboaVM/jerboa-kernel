//! What travels on the wire: Ethernet, ARP, IPv4, ICMP, UDP and TCP
//! headers, read and written.
//!
//! Every reader takes bytes someone else produced and answers `None` for
//! what it cannot make sense of; none trusts a length it has not compared
//! with the bytes it holds.

/// An IPv4 address, in the order it travels.
pub type Ip4 = [u8; 4];
/// An Ethernet address.
pub type Mac = [u8; 6];

pub const BROADCAST: Mac = [0xff; 6];
pub const ETH_LEN: usize = 14;
pub const ETH_IP4: u16 = 0x0800;
pub const ETH_ARP: u16 = 0x0806;
pub const ARP_LEN: usize = 28;
pub const IP4_LEN: usize = 20;
pub const UDP_LEN: usize = 8;
pub const TCP_LEN: usize = 20;
/// The longest TCP header: twenty bytes and forty of options.
pub const TCP_MAX: usize = 60;
pub const PROTO_ICMP: u8 = 1;
pub const PROTO_TCP: u8 = 6;
pub const PROTO_UDP: u8 = 17;

pub const FIN: u8 = 0x01;
pub const SYN: u8 = 0x02;
pub const RST: u8 = 0x04;
pub const PSH: u8 = 0x08;
pub const ACK: u8 = 0x10;

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn ip_at(b: &[u8], at: usize) -> Ip4 {
    [b[at], b[at + 1], b[at + 2], b[at + 3]]
}

/// The Internet checksum (RFC 1071), taken over several pieces. Every
/// piece but the last must have an even length.
#[derive(Clone, Copy, Default)]
pub struct Sum(u64);

impl Sum {
    pub fn new() -> Sum {
        Sum(0)
    }

    #[allow(
        clippy::should_implement_trait,
        reason = "adds bytes to a checksum, not two sums"
    )]
    pub fn add(mut self, bytes: &[u8]) -> Sum {
        let mut words = bytes.chunks_exact(8);
        for w in &mut words {
            // Four 16-bit words at a time: the carries are folded at the
            // end, and a 64-bit sum has room for any packet's worth.
            self.0 += u64::from(be16(w, 0))
                + u64::from(be16(w, 2))
                + u64::from(be16(w, 4))
                + u64::from(be16(w, 6));
        }
        let mut pairs = words.remainder().chunks_exact(2);
        for p in &mut pairs {
            self.0 += u64::from(be16(p, 0));
        }
        if let [last] = pairs.remainder() {
            self.0 += u64::from(*last) << 8;
        }
        self
    }

    pub fn add16(mut self, value: u16) -> Sum {
        self.0 += u64::from(value);
        self
    }

    /// The pseudo header TCP and UDP add to what they sum.
    pub fn pseudo(self, src: Ip4, dst: Ip4, proto: u8, len: usize) -> Sum {
        self.add(&src)
            .add(&dst)
            .add16(u16::from(proto))
            .add16(len as u16)
            .add16((len >> 16) as u16)
    }

    /// The sum folded to sixteen bits, not complemented.
    pub fn fold(self) -> u16 {
        let mut s = self.0;
        while s >> 16 != 0 {
            s = (s & 0xffff) + (s >> 16);
        }
        s as u16
    }

    /// The value that goes in a checksum field.
    pub fn finish(self) -> u16 {
        !self.fold()
    }

    /// Whether data that includes its checksum field adds up.
    pub fn ok(self) -> bool {
        self.fold() == 0xffff
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Eth {
    pub dst: Mac,
    pub src: Mac,
    pub kind: u16,
}

impl Eth {
    pub fn parse(frame: &[u8]) -> Option<(Eth, &[u8])> {
        if frame.len() < ETH_LEN {
            return None;
        }
        let mut dst = [0; 6];
        let mut src = [0; 6];
        dst.copy_from_slice(&frame[..6]);
        src.copy_from_slice(&frame[6..12]);
        Some((
            Eth {
                dst,
                src,
                kind: be16(frame, 12),
            },
            &frame[ETH_LEN..],
        ))
    }

    pub fn write(&self, out: &mut [u8]) {
        out[..6].copy_from_slice(&self.dst);
        out[6..12].copy_from_slice(&self.src);
        out[12..14].copy_from_slice(&self.kind.to_be_bytes());
    }
}

/// An ARP message for IPv4 over Ethernet (RFC 826).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arp {
    /// 1 asks, 2 answers.
    pub op: u16,
    pub sender_mac: Mac,
    pub sender_ip: Ip4,
    pub target_mac: Mac,
    pub target_ip: Ip4,
}

pub const ARP_REQUEST: u16 = 1;
pub const ARP_REPLY: u16 = 2;

impl Arp {
    pub fn parse(b: &[u8]) -> Option<Arp> {
        // Ethernet, IPv4, six and four bytes of address.
        if b.len() < ARP_LEN || b[..6] != [0, 1, 8, 0, 6, 4] {
            return None;
        }
        let mac = |at: usize| {
            let mut m = [0; 6];
            m.copy_from_slice(&b[at..at + 6]);
            m
        };
        Some(Arp {
            op: be16(b, 6),
            sender_mac: mac(8),
            sender_ip: ip_at(b, 14),
            target_mac: mac(18),
            target_ip: ip_at(b, 24),
        })
    }

    pub fn write(&self, out: &mut [u8]) {
        out[..6].copy_from_slice(&[0, 1, 8, 0, 6, 4]);
        out[6..8].copy_from_slice(&self.op.to_be_bytes());
        out[8..14].copy_from_slice(&self.sender_mac);
        out[14..18].copy_from_slice(&self.sender_ip);
        out[18..24].copy_from_slice(&self.target_mac);
        out[24..28].copy_from_slice(&self.target_ip);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv4 {
    pub src: Ip4,
    pub dst: Ip4,
    pub proto: u8,
    pub ttl: u8,
    /// The type of service: what the packet asks of the way.
    pub tos: u8,
    pub id: u16,
    /// The header's length: options are skipped, never read.
    pub header_len: usize,
    /// Header and payload.
    pub total_len: usize,
    /// More fragments follow, or this is not the first: the packet is a
    /// piece of a larger one.
    pub fragment: bool,
}

impl Ipv4 {
    /// Reads a packet's header and gives its payload, cut to the length
    /// the header states (a frame may carry padding after it).
    pub fn parse(b: &[u8]) -> Option<(Ipv4, &[u8])> {
        let ip = Ipv4::header(b, b.len())?;
        Some((ip, &b[ip.header_len..ip.total_len]))
    }

    /// Reads the header of a packet of `len` bytes of which `b` is the
    /// start: at least the header, not necessarily more.
    pub fn header(b: &[u8], len: usize) -> Option<Ipv4> {
        if b.len() < IP4_LEN || b[0] >> 4 != 4 {
            return None;
        }
        let header_len = usize::from(b[0] & 0xf) * 4;
        let total_len = usize::from(be16(b, 2));
        if header_len < IP4_LEN || total_len < header_len || len < total_len || b.len() < header_len
        {
            return None;
        }
        if !cfg!(fuzzing) && !Sum::new().add(&b[..header_len]).ok() {
            return None;
        }
        let frag = be16(b, 6);
        Some(Ipv4 {
            src: ip_at(b, 12),
            dst: ip_at(b, 16),
            proto: b[9],
            ttl: b[8],
            tos: b[1],
            id: be16(b, 4),
            header_len,
            total_len,
            fragment: frag & 0x3fff != 0,
        })
    }

    /// Writes a header without options, with "don't fragment" set.
    pub fn write(&self, out: &mut [u8]) {
        out[0] = 0x45;
        out[1] = self.tos;
        out[2..4].copy_from_slice(&(self.total_len as u16).to_be_bytes());
        out[4..6].copy_from_slice(&self.id.to_be_bytes());
        out[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        out[8] = self.ttl;
        out[9] = self.proto;
        out[10..12].copy_from_slice(&[0, 0]);
        out[12..16].copy_from_slice(&self.src);
        out[16..20].copy_from_slice(&self.dst);
        let sum = Sum::new().add(&out[..IP4_LEN]).finish();
        out[10..12].copy_from_slice(&sum.to_be_bytes());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Udp {
    pub src: u16,
    pub dst: u16,
    /// Header and payload.
    pub len: usize,
    pub checksum: u16,
}

impl Udp {
    pub fn parse(b: &[u8]) -> Option<(Udp, &[u8])> {
        let udp = Udp::header(b, b.len())?;
        Some((udp, &b[UDP_LEN..udp.len]))
    }

    /// Reads the header of a datagram that arrived in `available` bytes,
    /// of which `b` is the start.
    pub fn header(b: &[u8], available: usize) -> Option<Udp> {
        if b.len() < UDP_LEN {
            return None;
        }
        let len = usize::from(be16(b, 4));
        if len < UDP_LEN || len > available {
            return None;
        }
        Some(Udp {
            src: be16(b, 0),
            dst: be16(b, 2),
            len,
            checksum: be16(b, 6),
        })
    }

    /// Writes the header with the checksum field as given.
    pub fn write(&self, out: &mut [u8]) {
        out[0..2].copy_from_slice(&self.src.to_be_bytes());
        out[2..4].copy_from_slice(&self.dst.to_be_bytes());
        out[4..6].copy_from_slice(&(self.len as u16).to_be_bytes());
        out[6..8].copy_from_slice(&self.checksum.to_be_bytes());
    }
}

/// The TCP options this kernel reads and writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TcpOpts {
    pub mss: Option<u16>,
    pub wscale: Option<u8>,
    pub sack_permitted: bool,
    /// Ranges received beyond a hole, as `[left, right)`.
    pub sack: [(u32, u32); 3],
    pub sacks: u8,
}

impl TcpOpts {
    /// The bytes [`TcpOpts::write`] takes: a multiple of four.
    pub fn len(&self) -> usize {
        let mut n = 0;
        if self.mss.is_some() {
            n += 4;
        }
        if self.wscale.is_some() {
            n += 4;
        }
        if self.sack_permitted {
            n += 4;
        }
        if self.sacks > 0 {
            n += 4 + 8 * usize::from(self.sacks.min(3));
        }
        n
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn write(&self, out: &mut [u8]) {
        let mut at = 0;
        if let Some(mss) = self.mss {
            out[at..at + 2].copy_from_slice(&[2, 4]);
            out[at + 2..at + 4].copy_from_slice(&mss.to_be_bytes());
            at += 4;
        }
        if let Some(shift) = self.wscale {
            out[at..at + 4].copy_from_slice(&[1, 3, 3, shift]);
            at += 4;
        }
        if self.sack_permitted {
            out[at..at + 4].copy_from_slice(&[1, 1, 4, 2]);
            at += 4;
        }
        let sacks = usize::from(self.sacks.min(3));
        if sacks > 0 {
            out[at..at + 4].copy_from_slice(&[1, 1, 5, 2 + 8 * sacks as u8]);
            at += 4;
            for &(left, right) in &self.sack[..sacks] {
                out[at..at + 4].copy_from_slice(&left.to_be_bytes());
                out[at + 4..at + 8].copy_from_slice(&right.to_be_bytes());
                at += 8;
            }
        }
    }

    fn parse(mut b: &[u8]) -> TcpOpts {
        let mut opts = TcpOpts::default();
        while let Some(&kind) = b.first() {
            match kind {
                0 => break,
                1 => {
                    b = &b[1..];
                    continue;
                }
                _ => {}
            }
            let Some(&len) = b.get(1) else { break };
            let len = usize::from(len);
            if len < 2 || len > b.len() {
                // An option that lies about its length ends the reading:
                // what came before it stands.
                break;
            }
            let body = &b[2..len];
            match (kind, body.len()) {
                (2, 2) => opts.mss = Some(be16(body, 0)),
                (3, 1) => opts.wscale = Some(body[0]),
                (4, 0) => opts.sack_permitted = true,
                (5, n) if n % 8 == 0 => {
                    // A segment carries one SACK option, but nothing stops
                    // a peer from sending more: the blocks that do not fit
                    // are dropped, as the ones past the third always were.
                    let room = opts.sack.len() - usize::from(opts.sacks);
                    for block in body.chunks_exact(8).take(room) {
                        opts.sack[usize::from(opts.sacks)] = (be32(block, 0), be32(block, 4));
                        opts.sacks += 1;
                    }
                }
                _ => {}
            }
            b = &b[len..];
        }
        opts
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tcp {
    pub src: u16,
    pub dst: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub opts: TcpOpts,
}

impl Tcp {
    /// Reads a segment's header and gives its payload. The checksum is
    /// not looked at: whether it must be depends on who delivered it.
    pub fn parse(b: &[u8]) -> Option<(Tcp, &[u8])> {
        if b.len() < TCP_LEN {
            return None;
        }
        let header_len = usize::from(b[12] >> 4) * 4;
        if header_len < TCP_LEN || header_len > b.len() {
            return None;
        }
        Some((
            Tcp {
                src: be16(b, 0),
                dst: be16(b, 2),
                seq: be32(b, 4),
                ack: be32(b, 8),
                flags: b[13] & 0x3f,
                window: be16(b, 14),
                opts: TcpOpts::parse(&b[TCP_LEN..header_len]),
            },
            &b[header_len..],
        ))
    }

    pub fn header_len(&self) -> usize {
        TCP_LEN + self.opts.len()
    }

    /// Writes the header, options included, with a zero checksum.
    pub fn write(&self, out: &mut [u8]) {
        let len = self.header_len();
        out[0..2].copy_from_slice(&self.src.to_be_bytes());
        out[2..4].copy_from_slice(&self.dst.to_be_bytes());
        out[4..8].copy_from_slice(&self.seq.to_be_bytes());
        out[8..12].copy_from_slice(&self.ack.to_be_bytes());
        out[12] = ((len / 4) as u8) << 4;
        out[13] = self.flags;
        out[14..16].copy_from_slice(&self.window.to_be_bytes());
        out[16..20].copy_from_slice(&[0; 4]);
        self.opts.write(&mut out[TCP_LEN..len]);
    }
}

/// An ICMP echo request or reply: the only ICMP this kernel speaks.
pub const ICMP_ECHO: u8 = 8;
pub const ICMP_ECHO_REPLY: u8 = 0;
/// "Destination unreachable", of which code 3 is "port unreachable".
pub const ICMP_UNREACHABLE: u8 = 3;

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn checksum_of_the_rfc_example() {
        // RFC 1071, section 3.
        let data = [0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
        assert_eq!(Sum::new().add(&data).fold(), 0xddf2);
        // An odd tail counts as the high byte of a word.
        assert_eq!(Sum::new().add(&[0x12]).fold(), 0x1200);
        // In pieces it is the same sum.
        let whole = Sum::new().add(&data).finish();
        assert_eq!(Sum::new().add(&data[..4]).add(&data[4..]).finish(), whole);
    }

    #[test]
    fn ipv4_header_round_trip_and_its_checksum() {
        let h = Ipv4 {
            src: [10, 0, 0, 2],
            dst: [10, 0, 0, 1],
            proto: PROTO_TCP,
            ttl: 64,
            tos: 0x10,
            id: 7,
            header_len: IP4_LEN,
            total_len: 24,
            fragment: false,
        };
        let mut b = vec![0u8; 30];
        h.write(&mut b);
        b[20..24].copy_from_slice(b"data");
        let (back, payload) = Ipv4::parse(&b).unwrap();
        assert_eq!(back, h);
        // The frame's padding is not payload.
        assert_eq!(payload, b"data");
        b[8] ^= 1;
        assert_eq!(Ipv4::parse(&b), None, "a damaged header is refused");
    }

    #[test]
    fn ipv4_lengths_that_lie_are_refused() {
        let h = Ipv4 {
            src: [1, 1, 1, 1],
            dst: [2, 2, 2, 2],
            proto: PROTO_UDP,
            ttl: 1,
            tos: 0,
            id: 0,
            header_len: IP4_LEN,
            total_len: 40,
            fragment: false,
        };
        let mut b = vec![0u8; 40];
        h.write(&mut b);
        assert!(Ipv4::parse(&b).is_some());
        assert_eq!(Ipv4::parse(&b[..39]), None, "shorter than it says");
        assert_eq!(Ipv4::parse(&b[..10]), None);
        let mut short = b.clone();
        short[0] = 0x44;
        assert_eq!(Ipv4::parse(&short), None, "a header under 20 bytes");
        let mut six = b.clone();
        six[0] = 0x65;
        assert_eq!(Ipv4::parse(&six), None, "not version 4");
    }

    #[test]
    fn tcp_options_round_trip() {
        let t = Tcp {
            src: 1234,
            dst: 80,
            seq: 0xdead_beef,
            ack: 77,
            flags: SYN | ACK,
            window: 4096,
            opts: TcpOpts {
                mss: Some(1460),
                wscale: Some(7),
                sack_permitted: true,
                sack: [(10, 20), (30, 40), (0, 0)],
                sacks: 2,
            },
        };
        let mut b = vec![0u8; t.header_len() + 3];
        t.write(&mut b);
        let (back, payload) = Tcp::parse(&b).unwrap();
        assert_eq!(back, t);
        assert_eq!(payload.len(), 3);
    }

    #[test]
    fn tcp_options_with_more_sack_blocks_than_fit() {
        // Two SACK options of two blocks each: four blocks for three
        // places. The fuzzer found that this indexed past the array.
        let mut b = vec![0u8; TCP_LEN + 40];
        b[12] = 15 << 4;
        for (at, first) in [(TCP_LEN, 1u8), (TCP_LEN + 20, 5)] {
            b[at..at + 2].copy_from_slice(&[1, 1]);
            b[at + 2..at + 4].copy_from_slice(&[5, 18]);
            for i in 0..4u8 {
                b[at + 7 + 4 * usize::from(i)] = first + i;
            }
        }
        let (t, _) = Tcp::parse(&b).unwrap();
        assert_eq!(t.opts.sacks, 3);
        assert_eq!(t.opts.sack, [(1, 2), (3, 4), (5, 6)]);
    }

    #[test]
    fn tcp_options_that_lie_end_the_reading() {
        // MSS, then an option whose length runs past the header.
        let mut b = vec![0u8; 28];
        b[12] = 7 << 4;
        b[20..24].copy_from_slice(&[2, 4, 5, 0xb4]);
        b[24..28].copy_from_slice(&[3, 9, 1, 1]);
        let (t, _) = Tcp::parse(&b).unwrap();
        assert_eq!(t.opts.mss, Some(1460));
        assert_eq!(t.opts.wscale, None);
        // A zero length would loop for ever.
        b[24..28].copy_from_slice(&[9, 0, 0, 0]);
        assert!(Tcp::parse(&b).is_some());
        // A header longer than the segment.
        b[12] = 15 << 4;
        assert_eq!(Tcp::parse(&b), None);
    }

    #[test]
    fn arp_and_udp_round_trip() {
        let a = Arp {
            op: ARP_REQUEST,
            sender_mac: [2, 0, 0, 0, 0, 1],
            sender_ip: [10, 0, 0, 2],
            target_mac: [0; 6],
            target_ip: [10, 0, 0, 1],
        };
        let mut b = [0u8; ARP_LEN];
        a.write(&mut b);
        assert_eq!(Arp::parse(&b), Some(a));
        b[4] = 8;
        assert_eq!(Arp::parse(&b), None, "not six-byte addresses");

        let u = Udp {
            src: 53,
            dst: 4000,
            len: 11,
            checksum: 0,
        };
        let mut b = [0u8; 16];
        u.write(&mut b);
        let (back, payload) = Udp::parse(&b).unwrap();
        assert_eq!(back, u);
        assert_eq!(payload.len(), 3);
        b[5] = 200;
        assert_eq!(Udp::parse(&b), None, "longer than what arrived");
    }
}
