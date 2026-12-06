//! One stream connection over virtio-vsock (VIRTIO 1.2, section 5.10).
//!
//! The control channel runs over it on a VMM without a console device,
//! Firecracker's: the guest connects to a port of the host and the bytes
//! go both ways as they would over the console. This module is the
//! packet header and the bookkeeping of one connection the guest opened:
//! who may send how much (credit), and what a packet from the host means.
//! The driver moves the packets.
//!
//! Every packet that arrives is input from the host: its addresses, its
//! length and the data it carries are checked against the connection
//! before anything is believed.

/// Bytes of the header in front of every packet.
pub const HEADER_LEN: usize = 44;

/// The host's context id.
pub const HOST_CID: u64 = 2;

const TYPE_STREAM: u16 = 1;

const OP_REQUEST: u16 = 1;
const OP_RESPONSE: u16 = 2;
const OP_RST: u16 = 3;
const OP_SHUTDOWN: u16 = 4;
const OP_RW: u16 = 5;
const OP_CREDIT_UPDATE: u16 = 6;
const OP_CREDIT_REQUEST: u16 = 7;

/// `SHUTDOWN` flags: nothing more will be received, or sent.
const SHUTDOWN_RECEIVE: u32 = 1;
const SHUTDOWN_SEND: u32 = 2;

/// A packet header, as it is on the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Header {
    pub src_cid: u64,
    pub dst_cid: u64,
    pub src_port: u32,
    pub dst_port: u32,
    /// Bytes of data after the header.
    pub len: u32,
    pub kind: u16,
    pub op: u16,
    pub flags: u32,
    /// Bytes the sender keeps for what it receives.
    pub buf_alloc: u32,
    /// Bytes the sender has received and passed on, ever, modulo 2^32.
    pub fwd_cnt: u32,
}

impl Header {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0..8].copy_from_slice(&self.src_cid.to_le_bytes());
        b[8..16].copy_from_slice(&self.dst_cid.to_le_bytes());
        b[16..20].copy_from_slice(&self.src_port.to_le_bytes());
        b[20..24].copy_from_slice(&self.dst_port.to_le_bytes());
        b[24..28].copy_from_slice(&self.len.to_le_bytes());
        b[28..30].copy_from_slice(&self.kind.to_le_bytes());
        b[30..32].copy_from_slice(&self.op.to_le_bytes());
        b[32..36].copy_from_slice(&self.flags.to_le_bytes());
        b[36..40].copy_from_slice(&self.buf_alloc.to_le_bytes());
        b[40..44].copy_from_slice(&self.fwd_cnt.to_le_bytes());
        b
    }

    /// The header at the front of `b`; `None` when `b` is shorter.
    pub fn decode(b: &[u8]) -> Option<Header> {
        let b = b.get(..HEADER_LEN)?;
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap_or([0; 8]));
        let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap_or([0; 4]));
        let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
        Some(Header {
            src_cid: u64_at(0),
            dst_cid: u64_at(8),
            src_port: u32_at(16),
            dst_port: u32_at(20),
            len: u32_at(24),
            kind: u16_at(28),
            op: u16_at(30),
            flags: u32_at(32),
            buf_alloc: u32_at(36),
            fwd_cnt: u32_at(40),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The request is out; no answer yet.
    Connecting,
    Open,
    /// The host refused, reset or shut the connection, or broke the
    /// protocol. Nothing more goes either way.
    Closed,
}

/// What a packet from the host meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Not for this connection, or nothing to do.
    None,
    /// The host accepted the connection.
    Opened,
    /// Data: these bytes of the packet, after the header.
    Data(usize, usize),
    /// The host may let the guest send more.
    Credit,
    /// The connection is over.
    Closed,
}

/// One connection from the guest to a port of the host.
#[derive(Debug, Clone)]
pub struct Conn {
    guest_cid: u64,
    local_port: u32,
    host_port: u32,
    state: State,
    /// Room the guest keeps for data from the host.
    buf_alloc: u32,
    /// Bytes from the host taken in and passed on.
    rx_cnt: u32,
    fwd_cnt: u32,
    /// `fwd_cnt` as the host last heard it.
    fwd_told: u32,
    /// Bytes sent, and what the host said of its room.
    tx_cnt: u32,
    peer_buf_alloc: u32,
    peer_fwd_cnt: u32,
    /// The host asked how much room there is and has not been told.
    owe_credit: bool,
}

impl Conn {
    pub fn new(guest_cid: u64, local_port: u32, host_port: u32, buf_alloc: u32) -> Conn {
        Conn {
            guest_cid,
            local_port,
            host_port,
            state: State::Connecting,
            buf_alloc,
            rx_cnt: 0,
            fwd_cnt: 0,
            fwd_told: 0,
            tx_cnt: 0,
            peer_buf_alloc: 0,
            peer_fwd_cnt: 0,
            owe_credit: false,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    fn header(&mut self, op: u16, len: u32, flags: u32) -> Header {
        self.fwd_told = self.fwd_cnt;
        Header {
            src_cid: self.guest_cid,
            dst_cid: HOST_CID,
            src_port: self.local_port,
            dst_port: self.host_port,
            len,
            kind: TYPE_STREAM,
            op,
            flags,
            buf_alloc: self.buf_alloc,
            fwd_cnt: self.fwd_cnt,
        }
    }

    /// The packet that opens the connection.
    pub fn request(&mut self) -> Header {
        self.header(OP_REQUEST, 0, 0)
    }

    /// The packet that tells the host the connection is given up.
    pub fn reset(&mut self) -> Header {
        self.state = State::Closed;
        self.header(OP_RST, 0, 0)
    }

    /// Bytes the host has room for now.
    pub fn send_room(&self) -> usize {
        if self.state != State::Open {
            return 0;
        }
        let in_flight = self.tx_cnt.wrapping_sub(self.peer_fwd_cnt);
        self.peer_buf_alloc.saturating_sub(in_flight) as usize
    }

    /// The header of `len` bytes of data, which must fit `send_room`.
    pub fn data(&mut self, len: usize) -> Header {
        let len = len.min(self.send_room()) as u32;
        self.tx_cnt = self.tx_cnt.wrapping_add(len);
        self.header(OP_RW, len, 0)
    }

    /// The packet that asks the host how much room it has.
    pub fn credit_request(&mut self) -> Header {
        self.header(OP_CREDIT_REQUEST, 0, 0)
    }

    /// `n` bytes of data were passed on to whoever reads.
    pub fn consumed(&mut self, n: usize) {
        self.fwd_cnt = self.fwd_cnt.wrapping_add(n as u32);
    }

    /// Whether the host should hear of the room freed: it asked, or half
    /// of its window was freed since it last heard. Telling it sooner
    /// costs a packet for each read.
    pub fn credit_due(&self) -> bool {
        self.state == State::Open
            && (self.owe_credit || self.fwd_cnt.wrapping_sub(self.fwd_told) >= self.buf_alloc / 2)
    }

    pub fn credit_update(&mut self) -> Header {
        self.owe_credit = false;
        self.header(OP_CREDIT_UPDATE, 0, 0)
    }

    /// What packet `p` (header and data, `len` bytes of it valid) means.
    /// A packet of another connection is ignored; one of this connection
    /// that breaks the rules closes it.
    pub fn receive(&mut self, p: &[u8]) -> Event {
        let Some(h) = Header::decode(p) else {
            return Event::None;
        };
        if h.src_cid != HOST_CID
            || h.dst_cid != self.guest_cid
            || h.src_port != self.host_port
            || h.dst_port != self.local_port
        {
            return Event::None;
        }
        if self.state == State::Closed {
            return Event::None;
        }
        if h.kind != TYPE_STREAM {
            return self.close();
        }
        self.peer_buf_alloc = h.buf_alloc;
        self.peer_fwd_cnt = h.fwd_cnt;
        match (self.state, h.op) {
            (State::Connecting, OP_RESPONSE) => {
                self.state = State::Open;
                Event::Opened
            }
            (_, OP_RST) => self.close(),
            (State::Open, OP_SHUTDOWN) if h.flags & (SHUTDOWN_RECEIVE | SHUTDOWN_SEND) != 0 => {
                // Half a stream is no use to the control channel.
                self.close()
            }
            (State::Open, OP_RW) => {
                let len = h.len as usize;
                let room = self
                    .buf_alloc
                    .wrapping_sub(self.rx_cnt.wrapping_sub(self.fwd_cnt));
                // More than the packet holds, or than the guest had room
                // for: the host broke the protocol.
                if HEADER_LEN.checked_add(len).is_none_or(|end| end > p.len()) || h.len > room {
                    return self.close();
                }
                self.rx_cnt = self.rx_cnt.wrapping_add(h.len);
                if len == 0 {
                    Event::None
                } else {
                    Event::Data(HEADER_LEN, HEADER_LEN + len)
                }
            }
            (State::Open, OP_CREDIT_UPDATE) => Event::Credit,
            (State::Open, OP_CREDIT_REQUEST) => {
                self.owe_credit = true;
                Event::Credit
            }
            // A request to the guest, a second response, a shutdown
            // without flags: not this connection's protocol.
            _ => self.close(),
        }
    }

    fn close(&mut self) -> Event {
        self.state = State::Closed;
        Event::Closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    const GUEST: u64 = 3;
    const PORT: u32 = 1024;
    const HOST_PORT: u32 = 0x4a4b_4354;

    fn from_host(op: u16, data: &[u8], buf_alloc: u32, fwd_cnt: u32) -> Vec<u8> {
        let h = Header {
            src_cid: HOST_CID,
            dst_cid: GUEST,
            src_port: HOST_PORT,
            dst_port: PORT,
            len: data.len() as u32,
            kind: TYPE_STREAM,
            op,
            flags: 0,
            buf_alloc,
            fwd_cnt,
        };
        let mut p = h.encode().to_vec();
        p.extend_from_slice(data);
        p
    }

    fn open() -> Conn {
        let mut c = Conn::new(GUEST, PORT, HOST_PORT, 4096);
        let req = c.request();
        assert_eq!(
            (req.op, req.dst_cid, req.dst_port),
            (OP_REQUEST, HOST_CID, HOST_PORT)
        );
        assert_eq!(
            c.receive(&from_host(OP_RESPONSE, &[], 1000, 0)),
            Event::Opened
        );
        c
    }

    #[test]
    fn a_header_reads_back_as_written() {
        let h = Header {
            src_cid: 1,
            dst_cid: 2,
            src_port: 3,
            dst_port: 4,
            len: 5,
            kind: 6,
            op: 7,
            flags: 8,
            buf_alloc: 9,
            fwd_cnt: 10,
        };
        assert_eq!(Header::decode(&h.encode()), Some(h));
        assert_eq!(Header::decode(&h.encode()[..HEADER_LEN - 1]), None);
    }

    #[test]
    fn the_guest_sends_no_more_than_the_host_has_room_for() {
        let mut c = open();
        assert_eq!(c.send_room(), 1000);
        assert_eq!(c.data(600).len, 600);
        assert_eq!(c.send_room(), 400);
        assert_eq!(c.data(600).len, 400);
        assert_eq!(c.send_room(), 0);
        // The host passed 700 bytes on.
        assert_eq!(
            c.receive(&from_host(OP_CREDIT_UPDATE, &[], 1000, 700)),
            Event::Credit
        );
        assert_eq!(c.send_room(), 700);
    }

    #[test]
    fn room_is_counted_across_the_wrap_of_the_counters() {
        let mut c = open();
        c.tx_cnt = u32::MAX - 10;
        c.peer_fwd_cnt = u32::MAX - 10;
        assert_eq!(c.data(100).len, 100);
        assert_eq!(c.send_room(), 900);
        assert_eq!(
            c.receive(&from_host(OP_CREDIT_UPDATE, &[], 1000, 89)),
            Event::Credit
        );
        assert_eq!(c.send_room(), 1000);
    }

    #[test]
    fn data_is_found_after_the_header() {
        let mut c = open();
        let p = from_host(OP_RW, b"hello", 1000, 0);
        assert_eq!(c.receive(&p), Event::Data(HEADER_LEN, HEADER_LEN + 5));
        assert_eq!(&p[HEADER_LEN..HEADER_LEN + 5], b"hello");
    }

    #[test]
    fn data_beyond_the_room_given_closes_the_connection() {
        let mut c = open();
        assert!(matches!(
            c.receive(&from_host(OP_RW, &[0; 4000], 1000, 0)),
            Event::Data(..)
        ));
        assert_eq!(
            c.receive(&from_host(OP_RW, &[0; 97], 1000, 0)),
            Event::Closed
        );
        assert_eq!(c.state(), State::Closed);
    }

    #[test]
    fn room_comes_back_as_data_is_passed_on() {
        let mut c = open();
        assert!(matches!(
            c.receive(&from_host(OP_RW, &[0; 4096], 1000, 0)),
            Event::Data(..)
        ));
        assert!(!c.credit_due());
        c.consumed(4096);
        assert!(c.credit_due());
        assert_eq!(c.credit_update().fwd_cnt, 4096);
        assert!(!c.credit_due());
        assert!(matches!(
            c.receive(&from_host(OP_RW, &[0; 4096], 1000, 0)),
            Event::Data(..)
        ));
    }

    #[test]
    fn a_length_longer_than_the_packet_closes_the_connection() {
        let mut c = open();
        let mut p = from_host(OP_RW, b"abc", 1000, 0);
        p.truncate(HEADER_LEN + 2);
        assert_eq!(c.receive(&p), Event::Closed);
    }

    #[test]
    fn a_packet_of_another_connection_is_ignored() {
        let mut c = open();
        let mut p = from_host(OP_RST, &[], 1000, 0);
        p[20] ^= 1; // another local port
        assert_eq!(c.receive(&p), Event::None);
        assert_eq!(c.state(), State::Open);
    }

    #[test]
    fn a_refused_connection_is_closed() {
        let mut c = Conn::new(GUEST, PORT, HOST_PORT, 4096);
        c.request();
        assert_eq!(c.receive(&from_host(OP_RST, &[], 0, 0)), Event::Closed);
        assert_eq!(c.send_room(), 0);
    }

    #[test]
    fn data_before_the_answer_closes_the_connection() {
        let mut c = Conn::new(GUEST, PORT, HOST_PORT, 4096);
        c.request();
        assert_eq!(c.receive(&from_host(OP_RW, b"x", 0, 0)), Event::Closed);
    }

    #[test]
    fn the_host_asking_for_credit_is_answered() {
        let mut c = open();
        assert_eq!(
            c.receive(&from_host(OP_CREDIT_REQUEST, &[], 1000, 0)),
            Event::Credit
        );
        assert!(c.credit_due());
        assert_eq!(c.credit_update().op, OP_CREDIT_UPDATE);
        assert!(!c.credit_due());
    }

    #[test]
    fn a_shutdown_closes_the_connection() {
        let mut c = open();
        let mut p = from_host(OP_SHUTDOWN, &[], 1000, 0);
        p[32] = SHUTDOWN_SEND as u8;
        assert_eq!(c.receive(&p), Event::Closed);
    }
}
