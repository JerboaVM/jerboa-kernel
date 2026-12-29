//! One end of a TCP connection, as a machine that is told what happened
//! and says what to send.
//!
//! It owns no bytes to send and no socket: the caller keeps the data the
//! application wrote and builds the packets. The machine keeps the
//! sequence numbers, the windows, the timers and the data that arrived
//! ahead of a hole. That is what lets it run on the host, two of them
//! joined by a wire that loses, repeats and reorders.
//!
//! RFC 9293 for the states and the order a segment is looked at; RFC 5681
//! and 6582 for congestion (slow start, fast retransmit, NewReno); RFC
//! 6298 for the retransmission timer; RFC 7323 for the window scale; RFC
//! 2018 for the selective acknowledgments it sends (it does not use the
//! ones it receives); RFC 5961 for resets and SYNs it did not expect.

use alloc::vec::Vec;

use super::wire::{ACK, FIN, PSH, RST, SYN, Tcp, TcpOpts};

/// Data received, in whatever form the caller holds it.
#[allow(
    clippy::len_without_is_empty,
    reason = "the stack asks only for the length"
)]
pub trait Payload {
    fn len(&self) -> usize;
    /// Drops the first `n` bytes.
    fn advance(&mut self, n: usize);
    /// Keeps the first `n` bytes.
    fn truncate(&mut self, n: usize);
}

impl Payload for Vec<u8> {
    fn len(&self) -> usize {
        Vec::len(self)
    }
    fn advance(&mut self, n: usize) {
        self.drain(..n);
    }
    fn truncate(&mut self, n: usize) {
        Vec::truncate(self, n);
    }
}

const MS: u64 = 1_000_000;
const RTO_INITIAL: u64 = 1000 * MS;
const RTO_MIN: u64 = 200 * MS;
const RTO_MAX: u64 = 60_000 * MS;
/// How long an acknowledgment waits for data to ride on.
const DELACK: u64 = 40 * MS;
/// How long a closed connection remembers its peer, to answer a late
/// segment. Short: the address is wanted back by whoever restarts.
pub const TIME_WAIT: u64 = 2000 * MS;
/// Retransmissions of a SYN before giving up: about two minutes.
const SYN_RETRIES: u32 = 6;
/// Retransmissions of data before giving up.
const DATA_RETRIES: u32 = 15;
/// The shift this end asks the peer to apply to the windows it is sent:
/// windows up to 8 MiB, in steps of 128 bytes.
pub const WSCALE: u8 = 7;
/// Pieces of data kept beyond a hole, at the least: a larger receive
/// buffer keeps as many as its full segments, so that a window that lost
/// its first segment is not lost whole.
const OOO_MIN: usize = 64;
/// The segment size assumed of a peer that states none (RFC 9293, 3.7.1).
const MSS_DEFAULT: u16 = 536;
const CWND_MAX: usize = 1 << 30;

fn lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

fn le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}

/// A connection as Linux's `struct tcp_info` describes it, in the part of
/// it the kernel keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Info {
    /// `None` is a socket that listens.
    pub state: Option<State>,
    pub recovering: bool,
    pub retries: u32,
    pub snd_wscale: u8,
    pub rcv_wscale: u8,
    pub sack: bool,
    pub rto_ns: u64,
    pub rtt_ns: u64,
    pub rttvar_ns: u64,
    pub mss: usize,
    /// In segments, as Linux counts them.
    pub cwnd: usize,
    pub ssthresh: usize,
    pub unacked: usize,
    pub rcv_space: usize,
    pub total_retrans: u32,
}

impl Info {
    /// The bytes of `struct tcp_info` up to `tcpi_total_retrans`, which is
    /// what programs read; fields the kernel does not keep are 0.
    pub const LEN: usize = 104;

    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        b[0] = match self.state {
            None => 10,
            Some(State::Established) => 1,
            Some(State::SynSent) => 2,
            Some(State::SynRcvd) => 3,
            Some(State::FinWait1) => 4,
            Some(State::FinWait2) => 5,
            Some(State::TimeWait) => 6,
            Some(State::Closed) => 7,
            Some(State::CloseWait) => 8,
            Some(State::LastAck) => 9,
            Some(State::Closing) => 11,
        };
        // TCP_CA_Open or TCP_CA_Recovery.
        b[1] = if self.recovering { 3 } else { 0 };
        b[2] = self.retries.min(255) as u8;
        // TCPI_OPT_SACK and TCPI_OPT_WSCALE.
        let wscale = self.snd_wscale != 0 || self.rcv_wscale != 0;
        b[5] = u8::from(self.sack) << 1 | u8::from(wscale) << 2;
        b[6] = (self.snd_wscale & 0xf) | (self.rcv_wscale & 0xf) << 4;
        let us = |ns: u64| u32::try_from(ns / 1000).unwrap_or(u32::MAX);
        let n = |v: usize| u32::try_from(v).unwrap_or(u32::MAX);
        let mut put = |at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put(8, us(self.rto_ns));
        put(16, n(self.mss));
        put(20, n(self.mss));
        put(24, n(self.unacked));
        put(68, us(self.rtt_ns));
        put(72, us(self.rttvar_ns));
        put(76, n(self.ssthresh));
        put(80, n(self.cwnd));
        put(84, n(self.mss));
        put(96, n(self.rcv_space));
        put(100, self.total_retrans);
        b
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Closed,
    SynSent,
    SynRcvd,
    Established,
    /// This end closed first and its FIN is not acknowledged.
    FinWait1,
    /// Its FIN is acknowledged; the peer has not closed.
    FinWait2,
    /// The peer closed; this end has not.
    CloseWait,
    /// Both closed at once; this end's FIN is not acknowledged.
    Closing,
    /// The peer closed first; this end's FIN is not acknowledged.
    LastAck,
    TimeWait,
}

/// Why a connection ended without being closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Refused,
    Reset,
    TimedOut,
}

#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// The largest segment this end takes: the interface's MTU less forty.
    pub mss: u16,
    /// The most data one emitted segment carries. More than the segment
    /// size when whoever sends can cut it (the device, or the caller).
    pub gso: usize,
    /// Bytes received and not read that this end holds.
    pub rcv_buf: usize,
}

/// A segment to send. Its data is `len` bytes of what the application
/// wrote, starting `offset` bytes after the first one not acknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Out {
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub opts: TcpOpts,
    pub offset: usize,
    pub len: usize,
    /// The size to cut the data to, when `len` is larger.
    pub mss: u16,
}

#[derive(Debug, Clone, Copy)]
pub struct Keepalive {
    pub idle: u64,
    pub interval: u64,
    pub count: u32,
}

pub struct Tcb<P> {
    state: State,
    cfg: Config,
    error: Option<Error>,
    /// Something the owner may be waiting for changed.
    changed: bool,
    /// Nobody holds the socket: data that arrives has no reader.
    orphan: bool,

    // Sending.
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    /// The highest sequence number sent, plus one.
    snd_max: u32,
    snd_wnd: usize,
    snd_wl1: u32,
    snd_wl2: u32,
    /// The largest window the peer ever offered.
    max_wnd: usize,
    snd_wscale: u8,
    rcv_wscale: u8,
    /// The segment size used to send.
    mss: usize,
    /// Sequence number of the first byte the caller holds to send.
    buf_seq: u32,
    /// Bytes the caller holds, sent or not.
    queued: usize,
    fin_queued: bool,
    syn_pending: bool,
    nodelay: bool,

    cwnd: usize,
    ssthresh: usize,
    ca_acked: usize,
    dupacks: u32,
    in_recovery: bool,
    recover: u32,
    /// A segment to send again at `rexmit_seq`, once.
    rexmit_one: bool,
    rexmit_seq: u32,
    /// In a recovery, where the search for the next hole goes on: what
    /// lies before was sent again already.
    rexmit_next: u32,
    probe: bool,

    srtt: u64,
    rttvar: u64,
    rto: u64,
    rtt_sample: Option<(u32, u64)>,
    retries: u32,
    /// Segments sent again over the connection's life.
    total_retrans: u32,
    rexmit_at: Option<u64>,

    // Receiving.
    irs: u32,
    rcv_nxt: u32,
    /// The right edge of the window last advertised.
    rcv_adv: u32,
    /// Bytes handed to the caller that the application has not read.
    rcv_queued: usize,
    /// Bytes received since the last acknowledgment sent.
    rcv_unacked: usize,
    fin_rcvd: bool,
    sack_ok: bool,
    ooo: Vec<(u32, P)>,
    ack_now: bool,
    delack_at: Option<u64>,
    timewait_at: Option<u64>,
    rst_out: Option<Out>,

    keepalive: Option<Keepalive>,
    keep_probes: u32,
    keep_probe: bool,
    last_rx: u64,

    /// How long what was sent may go unanswered (RFC 5482), in place of
    /// a number of retransmissions.
    user_timeout: Option<u64>,
    /// Since when it has, once it had to be sent again or the window
    /// asked about.
    stalled_since: Option<u64>,
    syn_retries: u32,
}

impl<P: Payload> Tcb<P> {
    fn new(cfg: Config, iss: u32, now: u64, state: State) -> Self {
        Tcb {
            state,
            cfg,
            error: None,
            changed: false,
            orphan: false,
            iss,
            snd_una: iss,
            snd_nxt: iss,
            snd_max: iss,
            snd_wnd: 0,
            snd_wl1: 0,
            snd_wl2: 0,
            max_wnd: 0,
            snd_wscale: 0,
            rcv_wscale: 0,
            mss: usize::from(MSS_DEFAULT),
            buf_seq: iss.wrapping_add(1),
            queued: 0,
            fin_queued: false,
            syn_pending: true,
            nodelay: false,
            cwnd: 0,
            ssthresh: CWND_MAX,
            ca_acked: 0,
            dupacks: 0,
            in_recovery: false,
            recover: iss,
            rexmit_one: false,
            rexmit_seq: iss,
            rexmit_next: iss,
            probe: false,
            srtt: 0,
            rttvar: 0,
            rto: RTO_INITIAL,
            rtt_sample: None,
            retries: 0,
            total_retrans: 0,
            rexmit_at: None,
            irs: 0,
            rcv_nxt: 0,
            rcv_adv: 0,
            rcv_queued: 0,
            rcv_unacked: 0,
            fin_rcvd: false,
            sack_ok: false,
            ooo: Vec::new(),
            ack_now: false,
            delack_at: None,
            timewait_at: None,
            rst_out: None,
            keepalive: None,
            keep_probes: 0,
            keep_probe: false,
            last_rx: now,
            user_timeout: None,
            stalled_since: None,
            syn_retries: SYN_RETRIES,
        }
    }

    /// A connection this end opens: [`Tcb::output`] sends its SYN.
    pub fn connect(cfg: Config, iss: u32, now: u64) -> Self {
        Self::new(cfg, iss, now, State::SynSent)
    }

    /// A connection opened by the SYN `syn`, which a listener received.
    pub fn accept(cfg: Config, iss: u32, syn: &Tcp, now: u64) -> Self {
        let mut tcb = Self::new(cfg, iss, now, State::SynRcvd);
        tcb.take_syn(syn);
        tcb
    }

    fn take_syn(&mut self, syn: &Tcp) {
        self.irs = syn.seq;
        self.rcv_nxt = syn.seq.wrapping_add(1);
        self.rcv_adv = self.rcv_nxt;
        let peer = syn.opts.mss.unwrap_or(MSS_DEFAULT).max(64);
        self.mss = usize::from(peer.min(self.cfg.mss));
        if let Some(shift) = syn.opts.wscale {
            self.snd_wscale = shift.min(14);
            self.rcv_wscale = WSCALE;
        }
        self.sack_ok = syn.opts.sack_permitted;
        // RFC 6928: ten segments to start with.
        self.cwnd = 10 * self.mss;
        // A SYN's own window is never scaled.
        self.snd_wnd = usize::from(syn.window);
        self.max_wnd = self.snd_wnd;
        self.snd_wl1 = syn.seq;
        self.snd_wl2 = self.snd_una;
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// Why the connection ended, once: the next call says `None`.
    pub fn take_error(&mut self) -> Option<Error> {
        self.error.take()
    }

    pub fn error(&self) -> Option<Error> {
        self.error
    }

    /// Whether something changed since the last call.
    pub fn take_changed(&mut self) -> bool {
        core::mem::take(&mut self.changed)
    }

    /// Whether the peer closed its side and everything it sent before was
    /// handed over.
    pub fn peer_closed(&self) -> bool {
        self.fin_rcvd
    }

    /// Whether the application may still write.
    pub fn can_send(&self) -> bool {
        matches!(self.state, State::Established | State::CloseWait) && !self.fin_queued
    }

    /// Whether the connection was ever set up and is not over.
    pub fn connected(&self) -> bool {
        !matches!(self.state, State::Closed | State::SynSent | State::SynRcvd)
    }

    /// Bytes the caller holds that were written and not acknowledged.
    pub fn queued(&self) -> usize {
        self.queued
    }

    /// Bytes written and not yet sent for the first time.
    pub fn unsent(&self) -> usize {
        let end = self.data_end();
        end.wrapping_sub(if lt(self.snd_max, end) {
            self.snd_max
        } else {
            end
        }) as usize
    }

    pub fn mss(&self) -> usize {
        self.mss
    }

    /// What `TCP_INFO` reports of the connection.
    pub fn info(&self) -> Info {
        let mss = self.mss.max(1);
        let flight = self.snd_max.wrapping_sub(self.snd_una) as usize;
        Info {
            state: Some(self.state),
            recovering: self.in_recovery,
            retries: self.retries,
            snd_wscale: self.snd_wscale,
            rcv_wscale: self.rcv_wscale,
            sack: self.sack_ok,
            rto_ns: self.rto,
            rtt_ns: self.srtt,
            rttvar_ns: self.rttvar,
            mss: self.mss,
            cwnd: self.cwnd / mss,
            ssthresh: self.ssthresh.min(CWND_MAX) / mss,
            unacked: flight.div_ceil(mss),
            rcv_space: self.cfg.rcv_buf,
            total_retrans: self.total_retrans,
        }
    }

    pub fn set_nodelay(&mut self, on: bool) {
        self.nodelay = on;
    }

    pub fn nodelay(&self) -> bool {
        self.nodelay
    }

    pub fn set_rcv_buf(&mut self, bytes: usize) {
        self.cfg.rcv_buf = bytes.min(65535 << WSCALE);
    }

    pub fn set_gso(&mut self, gso: usize) {
        self.cfg.gso = gso;
    }

    pub fn set_keepalive(&mut self, keepalive: Option<Keepalive>) {
        self.keepalive = keepalive;
        self.keep_probes = 0;
    }

    /// Ends the connection once what it sent, or a shut window, has gone
    /// unanswered for `timeout`; `None` for the usual number of tries.
    pub fn set_user_timeout(&mut self, timeout: Option<u64>) {
        self.user_timeout = timeout;
    }

    /// How many times a SYN is sent again before giving up.
    pub fn set_syn_retries(&mut self, retries: u32) {
        self.syn_retries = retries;
    }

    fn user_deadline(&self) -> Option<u64> {
        Some(self.stalled_since? + self.user_timeout?)
    }

    /// Nobody will read or write any more: what arrives from here on is
    /// answered with a reset.
    pub fn orphan(&mut self) {
        self.orphan = true;
    }

    /// The application wrote `n` more bytes.
    pub fn queue(&mut self, n: usize) {
        debug_assert!(
            self.can_send() || self.state == State::SynSent || self.state == State::SynRcvd
        );
        self.queued += n;
    }

    /// The application read `n` bytes of what was handed over.
    pub fn consumed(&mut self, n: usize) {
        self.rcv_queued = self.rcv_queued.saturating_sub(n);
        if self.fin_rcvd {
            // The peer sends no more: room is of no use to it, and it may
            // not even be there to hear of it.
            return;
        }
        // Tell the peer once the window it knows of has grown by a good
        // part: two segments or half the buffer.
        let free = self.cfg.rcv_buf.saturating_sub(self.rcv_queued);
        let known = self.rcv_adv.wrapping_sub(self.rcv_nxt) as usize;
        if free >= known + (2 * self.mss).min(self.cfg.rcv_buf / 2) {
            self.ack_now = true;
        }
    }

    /// The application closed its side: a FIN follows the data written.
    pub fn close(&mut self) {
        match self.state {
            State::SynSent => self.end(None),
            // Before the peer has answered the SYN+ACK the FIN waits:
            // the answer is still owed its repeats, and the FIN's
            // number comes after it.
            State::SynRcvd => self.fin_queued = true,
            State::Established => {
                self.fin_queued = true;
                self.state = State::FinWait1;
            }
            State::CloseWait => {
                self.fin_queued = true;
                self.state = State::LastAck;
            }
            _ => {}
        }
    }

    /// Ends the connection at once: the peer is sent a reset.
    pub fn abort(&mut self) {
        if !matches!(self.state, State::Closed | State::SynSent | State::TimeWait) {
            self.rst_out = Some(Out {
                seq: self.snd_nxt,
                ack: self.rcv_nxt,
                flags: RST | ACK,
                window: 0,
                opts: TcpOpts::default(),
                offset: 0,
                len: 0,
                mss: 0,
            });
        }
        self.end(None);
    }

    fn end(&mut self, error: Option<Error>) {
        self.state = State::Closed;
        if error.is_some() {
            self.error = error;
        }
        self.changed = true;
        self.rexmit_at = None;
        self.delack_at = None;
        self.timewait_at = None;
        self.stalled_since = None;
        self.ack_now = false;
        self.ooo.clear();
    }

    fn data_end(&self) -> u32 {
        self.buf_seq.wrapping_add(self.queued as u32)
    }

    /// The earliest time [`Tcb::on_timers`] has something to do.
    pub fn deadline(&self) -> Option<u64> {
        let keep = self.keep_deadline();
        let user = self.user_deadline();
        [self.rexmit_at, self.delack_at, self.timewait_at, keep, user]
            .into_iter()
            .flatten()
            .min()
    }

    fn keep_deadline(&self) -> Option<u64> {
        let k = self.keepalive?;
        if !self.connected() || self.state == State::TimeWait {
            return None;
        }
        Some(self.last_rx + k.idle + u64::from(self.keep_probes) * k.interval)
    }

    /// Time passed. [`Tcb::output`] must be called after.
    pub fn on_timers(&mut self, now: u64) {
        if self.timewait_at.is_some_and(|t| t <= now) {
            self.end(None);
            return;
        }
        if self.delack_at.is_some_and(|t| t <= now) {
            self.delack_at = None;
            self.ack_now = true;
        }
        if self.keep_deadline().is_some_and(|t| t <= now) {
            let k = self.keepalive.expect("a deadline needs the setting");
            // With a user timeout it is the time that counts, not how
            // often the peer was asked.
            let dead = match self.user_timeout {
                Some(limit) => self.keep_probes > 0 && now >= self.last_rx + limit,
                None => self.keep_probes >= k.count,
            };
            if dead {
                self.rst_out = Some(Out {
                    seq: self.snd_nxt,
                    ack: self.rcv_nxt,
                    flags: RST | ACK,
                    window: 0,
                    opts: TcpOpts::default(),
                    offset: 0,
                    len: 0,
                    mss: 0,
                });
                self.end(Some(Error::TimedOut));
                return;
            }
            self.keep_probes += 1;
            self.keep_probe = true;
        }
        if self.user_deadline().is_some_and(|t| t <= now) {
            self.end(Some(Error::TimedOut));
            return;
        }
        if self.rexmit_at.is_some_and(|t| t <= now) {
            self.rexmit_at = None;
            self.on_rexmit(now);
        }
    }

    fn on_rexmit(&mut self, now: u64) {
        if !matches!(self.state, State::Closed | State::TimeWait) && self.stalled_since.is_none() {
            // The timer ran since what it is for was sent.
            self.stalled_since = Some(now.saturating_sub(self.rto));
            if self.user_deadline().is_some_and(|t| t <= now) {
                self.end(Some(Error::TimedOut));
                return;
            }
        }
        match self.state {
            State::Closed | State::TimeWait => return,
            State::SynSent | State::SynRcvd => {
                self.retries += 1;
                if self.retries > self.syn_retries {
                    self.end(Some(Error::TimedOut));
                    return;
                }
                self.total_retrans += 1;
                self.syn_pending = true;
            }
            _ if self.snd_una != self.snd_max && self.snd_wnd > 0 => {
                self.retries += 1;
                if self.retries > DATA_RETRIES && self.user_timeout.is_none() {
                    self.end(Some(Error::TimedOut));
                    return;
                }
                self.total_retrans += 1;
                let flight = self.snd_max.wrapping_sub(self.snd_una) as usize;
                self.ssthresh = (flight / 2).max(2 * self.mss);
                self.cwnd = self.mss;
                self.ca_acked = 0;
                // Everything from the first byte not acknowledged goes
                // again, as the window allows.
                self.snd_nxt = self.snd_una;
                self.in_recovery = false;
                self.dupacks = 0;
                self.rexmit_one = false;
                self.rexmit_next = self.snd_una;
            }
            // The window is shut, or too small to be worth a segment:
            // one byte asks. A peer that says "no room" is alive, so
            // this is not a loss and is repeated for as long as it takes.
            _ => {
                self.snd_nxt = self.snd_una;
                self.probe = true;
            }
        }
        // Karn: what is measured after a retransmission says nothing.
        self.rtt_sample = None;
        self.rto = (self.rto * 2).min(RTO_MAX);
        self.rexmit_at = Some(now + self.rto);
    }

    fn window(&mut self) -> u16 {
        let mut free = self.cfg.rcv_buf.saturating_sub(self.rcv_queued);
        // A window too small to be worth filling is said to be none
        // (RFC 9293, 3.8.6.2.2).
        if free < self.mss.min(self.cfg.rcv_buf / 2) {
            free = 0;
        }
        // What was promised is never taken back: scaling rounds the wire value
        // down to a multiple of `1 << shift`, so `rcv_adv` only moves forward
        // and never trims bytes already promised to the peer.
        let promised = self.rcv_adv.wrapping_sub(self.rcv_nxt) as usize;
        let shift = self.rcv_wscale;
        let units = (free.max(promised) >> shift).min(0xffff);
        let offered = units << shift;
        if offered > promised {
            self.rcv_adv = self.rcv_nxt.wrapping_add(offered as u32);
        }
        units as u16
    }

    fn sack_blocks(&self, opts: &mut TcpOpts) {
        if !self.sack_ok || self.ooo.is_empty() {
            return;
        }
        let mut current: Option<(u32, u32)> = None;
        for (seq, p) in &self.ooo {
            let end = seq.wrapping_add(p.len() as u32);
            match &mut current {
                Some((_, right)) if le(*seq, *right) => {
                    if lt(*right, end) {
                        *right = end;
                    }
                }
                _ => {
                    if let Some(block) = current.take()
                        && usize::from(opts.sacks) < opts.sack.len()
                    {
                        opts.sack[usize::from(opts.sacks)] = block;
                        opts.sacks += 1;
                    }
                    current = Some((*seq, end));
                }
            }
        }
        if let Some(block) = current
            && usize::from(opts.sacks) < opts.sack.len()
        {
            opts.sack[usize::from(opts.sacks)] = block;
            opts.sacks += 1;
        }
    }

    /// Says what to send now. `emit` is called once per segment. No more
    /// than `limit` segments of data are sent for the first time: the
    /// answer is whether that is what stopped it, and the caller calls
    /// again when whatever it sends through has room.
    pub fn output(&mut self, now: u64, limit: usize, emit: &mut impl FnMut(&Out)) -> bool {
        if let Some(rst) = self.rst_out.take() {
            emit(&rst);
        }
        let mut blocked = false;
        let mut budget = limit;
        match self.state {
            State::Closed => return false,
            State::SynSent | State::SynRcvd => {
                if core::mem::take(&mut self.syn_pending) {
                    let ack = self.state == State::SynRcvd;
                    let opts = TcpOpts {
                        mss: Some(self.cfg.mss),
                        // In an answer, only what the peer offered.
                        wscale: (!ack || self.rcv_wscale != 0).then_some(WSCALE),
                        sack_permitted: !ack || self.sack_ok,
                        ..TcpOpts::default()
                    };
                    let window = self.cfg.rcv_buf.min(0xffff) as u16;
                    if ack {
                        self.rcv_adv = self.rcv_nxt.wrapping_add(u32::from(window));
                    }
                    emit(&Out {
                        seq: self.iss,
                        ack: if ack { self.rcv_nxt } else { 0 },
                        flags: if ack { SYN | ACK } else { SYN },
                        window,
                        opts,
                        offset: 0,
                        len: 0,
                        mss: 0,
                    });
                    self.snd_nxt = self.iss.wrapping_add(1);
                    self.snd_max = self.snd_nxt;
                    if self.rtt_sample.is_none() && self.retries == 0 {
                        self.rtt_sample = Some((self.iss, now));
                    }
                    if self.rexmit_at.is_none() {
                        self.rexmit_at = Some(now + self.rto);
                    }
                }
                return false;
            }
            _ => {}
        }

        let mut sent = false;
        let end = self.data_end();
        if core::mem::take(&mut self.rexmit_one) {
            // A segment the peer is missing, once: the first one not
            // acknowledged, or a hole further on that it reported.
            let seq = if lt(self.rexmit_seq, self.snd_una) {
                self.snd_una
            } else {
                self.rexmit_seq
            };
            let len = (end.wrapping_sub(seq) as i32).max(0) as usize;
            let len = len
                .min(self.mss)
                .min(self.snd_wnd.max(1))
                .min(self.rexmit_next.wrapping_sub(seq).max(1) as usize);
            let fin = self.fin_queued && seq.wrapping_add(len as u32) == end;
            if len > 0 || fin {
                self.emit_data(seq, len, fin, emit);
                sent = true;
            }
        }
        loop {
            if lt(end, self.snd_nxt) {
                // The FIN is sent: nothing follows it.
                break;
            }
            let avail = end.wrapping_sub(self.snd_nxt) as usize;
            let flight = self.snd_nxt.wrapping_sub(self.snd_una) as usize;
            let mut usable = self.cwnd.min(self.snd_wnd).saturating_sub(flight);
            if self.probe && usable == 0 && flight == 0 {
                usable = 1;
            }
            let mut len = avail.min(usable).min(self.cfg.gso.max(self.mss));
            if len > self.mss && len < avail {
                len -= len % self.mss;
            }
            let fin = self.fin_queued && len == avail;
            let go = if len == 0 {
                fin
            } else if len >= self.mss || self.probe {
                true
            } else if len == avail {
                // The last of what there is to send. Nagle: a small
                // segment waits while earlier data is on its way.
                self.nodelay || flight == 0 || fin
            } else {
                // The window, not the data, makes it small: worth it
                // only if the peer's window is small as a whole.
                len >= self.max_wnd / 2 && self.max_wnd > 0
            };
            if !go {
                break;
            }
            if budget == 0 {
                blocked = true;
                break;
            }
            budget -= 1;
            let seq = self.snd_nxt;
            self.emit_data(seq, len, fin, emit);
            sent = true;
            self.probe = false;
            self.snd_nxt = seq.wrapping_add(len as u32 + u32::from(fin));
            if lt(self.snd_max, self.snd_nxt) {
                if self.rtt_sample.is_none() {
                    self.rtt_sample = Some((seq, now));
                }
                self.snd_max = self.snd_nxt;
            }
            if self.rexmit_at.is_none() {
                self.rexmit_at = Some(now + self.rto);
            }
            if fin {
                break;
            }
        }
        // Data held back with nothing on its way: only a timer gets it
        // moving again if the peer's next word is lost.
        if !blocked
            && self.rexmit_at.is_none()
            && self.snd_una == self.snd_max
            && lt(self.snd_nxt, end.wrapping_add(u32::from(self.fin_queued)))
        {
            self.rexmit_at = Some(now + self.rto);
        }
        if core::mem::take(&mut self.keep_probe) && !sent {
            // A sequence number the peer already has: it must answer.
            let window = self.window();
            emit(&Out {
                seq: self.snd_una.wrapping_sub(1),
                ack: self.rcv_nxt,
                flags: ACK,
                window,
                opts: TcpOpts::default(),
                offset: 0,
                len: 0,
                mss: 0,
            });
        }
        if self.ack_now && !sent {
            let mut opts = TcpOpts::default();
            self.sack_blocks(&mut opts);
            let window = self.window();
            emit(&Out {
                // Not `snd_nxt`: after a timeout that points back at
                // data sent before, and the peer would take a segment
                // from there for an old one and not read what it says.
                seq: self.snd_max,
                ack: self.rcv_nxt,
                flags: ACK,
                window,
                opts,
                offset: 0,
                len: 0,
                mss: 0,
            });
            self.acked_now();
        }
        blocked
    }

    fn acked_now(&mut self) {
        self.ack_now = false;
        self.delack_at = None;
        self.rcv_unacked = 0;
    }

    fn emit_data(&mut self, seq: u32, len: usize, fin: bool, emit: &mut impl FnMut(&Out)) {
        let mut flags = ACK;
        if fin {
            flags |= FIN;
        }
        if len > 0 && seq.wrapping_add(len as u32) == self.data_end() {
            flags |= PSH;
        }
        let mut opts = TcpOpts::default();
        self.sack_blocks(&mut opts);
        let window = self.window();
        emit(&Out {
            seq,
            ack: self.rcv_nxt,
            flags,
            window,
            opts,
            offset: seq.wrapping_sub(self.buf_seq) as usize,
            len,
            mss: self.mss as u16,
        });
        self.acked_now();
    }

    /// A segment arrived. `deliver` is given the data that is next in
    /// order, piece by piece. Returns how many bytes of what the
    /// application wrote the peer acknowledged: the caller drops them
    /// from the front of what it holds, before calling [`Tcb::output`],
    /// which it does after every segment and not once for several: the
    /// peer finds a loss by counting the answers.
    pub fn input(
        &mut self,
        h: &Tcp,
        mut payload: P,
        now: u64,
        deliver: &mut impl FnMut(P),
    ) -> usize {
        if self.state == State::Closed {
            return 0;
        }
        self.last_rx = now;
        self.keep_probes = 0;
        if self.state == State::SynSent {
            self.input_syn_sent(h, now);
            return 0;
        }

        // Is any of it in the window?
        let mut len = payload.len();
        let seg_len = len as u32 + u32::from(h.flags & SYN != 0) + u32::from(h.flags & FIN != 0);
        let wnd = self.rcv_adv.wrapping_sub(self.rcv_nxt);
        let inside = |s: u32| le(self.rcv_nxt, s) && lt(s, self.rcv_nxt.wrapping_add(wnd));
        let acceptable = match (seg_len, wnd) {
            (0, 0) => h.seq == self.rcv_nxt,
            (0, _) => inside(h.seq) || h.seq == self.rcv_nxt,
            // No room, but what the segment acknowledges still counts
            // (RFC 9293, 3.10.7.4): its data is cut off below.
            (_, 0) => h.seq == self.rcv_nxt,
            _ => inside(h.seq) || inside(h.seq.wrapping_add(seg_len - 1)),
        };
        if self.state == State::SynRcvd && h.flags & SYN != 0 && h.seq == self.irs {
            // The peer did not get the answer to its SYN.
            self.syn_pending = h.flags & ACK == 0;
            return 0;
        }
        if !acceptable {
            if h.flags & RST == 0 {
                self.ack_now = true;
            }
            return 0;
        }
        if h.flags & RST != 0 {
            if h.seq == self.rcv_nxt {
                self.end(match self.state {
                    State::SynRcvd => Some(Error::Refused),
                    // Both sides had closed: nothing was lost, and the
                    // peer forgetting first is no error.
                    State::TimeWait => None,
                    _ => Some(Error::Reset),
                });
            } else {
                // In the window but not exact: whoever sent it must
                // prove it knows where the connection is.
                self.ack_now = true;
            }
            return 0;
        }
        if h.flags & SYN != 0 {
            self.ack_now = true;
            return 0;
        }
        if h.flags & ACK == 0 {
            return 0;
        }
        if self.state == State::SynRcvd {
            if lt(self.snd_una, h.ack) && le(h.ack, self.snd_max) {
                self.state = if self.fin_queued {
                    State::FinWait1
                } else {
                    State::Established
                };
                self.changed = true;
                self.snd_wnd = usize::from(h.window) << self.snd_wscale;
                self.max_wnd = self.snd_wnd;
                self.snd_wl1 = h.seq;
                self.snd_wl2 = h.ack;
            } else {
                self.rst_out = Some(Out {
                    seq: h.ack,
                    ack: 0,
                    flags: RST,
                    window: 0,
                    opts: TcpOpts::default(),
                    offset: 0,
                    len: 0,
                    mss: 0,
                });
                return 0;
            }
        }
        let Some(acked) = self.input_ack(h, len, now) else {
            return 0;
        };
        if self.state == State::Closed {
            return acked;
        }

        // The data: what was already received is cut off the front, what
        // lies beyond the window off the back.
        let mut seq = h.seq;
        let mut fin = h.flags & FIN != 0;
        if lt(seq, self.rcv_nxt) {
            let old = self.rcv_nxt.wrapping_sub(seq) as usize;
            // Something sent again: the peer did not see the
            // acknowledgment.
            self.ack_now = true;
            if old >= len {
                // A FIN alone is one past the data.
                fin = fin && old == len;
                payload.truncate(0);
                len = 0;
            } else {
                payload.advance(old);
                len -= old;
            }
            seq = self.rcv_nxt;
        }
        let room = self.rcv_adv.wrapping_sub(seq) as usize;
        if len > room {
            // The peer is told where the window ends.
            self.ack_now = true;
            payload.truncate(room);
            len = room;
            fin = false;
        }
        let receiving = matches!(
            self.state,
            State::Established | State::FinWait1 | State::FinWait2
        );
        if len > 0 && !receiving {
            len = 0;
        }
        if len > 0 && self.orphan {
            // Data for an application that is gone.
            self.abort();
            return acked;
        }
        if len > 0 {
            if seq == self.rcv_nxt {
                self.take_data(len);
                deliver(payload);
                let filled = self.drain_ooo(deliver);
                self.changed = true;
                if filled || !self.ooo.is_empty() || self.rcv_unacked >= 2 * self.mss {
                    self.ack_now = true;
                } else if self.delack_at.is_none() {
                    self.delack_at = Some(now + DELACK);
                }
            } else {
                self.keep_ooo(seq, payload);
                self.ack_now = true;
                fin = false;
            }
        }
        if fin && seq.wrapping_add(len as u32) == self.rcv_nxt && !self.fin_rcvd {
            self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
            if lt(self.rcv_adv, self.rcv_nxt) {
                self.rcv_adv = self.rcv_nxt;
            }
            self.fin_rcvd = true;
            self.ack_now = true;
            self.changed = true;
            match self.state {
                State::Established => self.state = State::CloseWait,
                State::FinWait1 => self.state = State::Closing,
                State::FinWait2 => {
                    self.state = State::TimeWait;
                    self.rexmit_at = None;
                    self.timewait_at = Some(now + TIME_WAIT);
                }
                _ => {}
            }
        } else if fin && self.state == State::TimeWait {
            // The peer did not see the last acknowledgment.
            self.ack_now = true;
            self.timewait_at = Some(now + TIME_WAIT);
        }
        acked
    }

    fn take_data(&mut self, len: usize) {
        self.rcv_nxt = self.rcv_nxt.wrapping_add(len as u32);
        self.rcv_queued += len;
        self.rcv_unacked += len;
    }

    fn keep_ooo(&mut self, seq: u32, payload: P) {
        let end = seq.wrapping_add(payload.len() as u32);
        // Kept in order of sequence number; a piece wholly inside one
        // already held adds nothing.
        let mut at = self.ooo.len();
        for (i, (s, p)) in self.ooo.iter().enumerate() {
            let e = s.wrapping_add(p.len() as u32);
            if le(*s, seq) && le(end, e) {
                return;
            }
            if lt(seq, *s) {
                at = i;
                break;
            }
        }
        if self.ooo.len() >= OOO_MIN.max(self.cfg.rcv_buf / self.mss.max(1)) {
            // The farthest piece goes: the nearest are the ones that
            // let the window move.
            if at == self.ooo.len() {
                return;
            }
            self.ooo.pop();
        }
        self.ooo.insert(at, (seq, payload));
    }

    /// Hands over what was waiting behind a hole that is now filled.
    fn drain_ooo(&mut self, deliver: &mut impl FnMut(P)) -> bool {
        let mut any = false;
        while let Some((seq, _)) = self.ooo.first() {
            if lt(self.rcv_nxt, *seq) {
                break;
            }
            let (seq, mut p) = self.ooo.remove(0);
            let old = self.rcv_nxt.wrapping_sub(seq) as usize;
            if old >= p.len() {
                continue;
            }
            p.advance(old);
            self.take_data(p.len());
            deliver(p);
            any = true;
        }
        any
    }

    fn input_syn_sent(&mut self, h: &Tcp, now: u64) {
        let ack_ok = h.flags & ACK != 0 && h.ack == self.iss.wrapping_add(1);
        if h.flags & ACK != 0 && !ack_ok {
            if h.flags & RST == 0 {
                self.rst_out = Some(Out {
                    seq: h.ack,
                    ack: 0,
                    flags: RST,
                    window: 0,
                    opts: TcpOpts::default(),
                    offset: 0,
                    len: 0,
                    mss: 0,
                });
            }
            return;
        }
        if h.flags & RST != 0 {
            if ack_ok {
                self.end(Some(Error::Refused));
            }
            return;
        }
        if h.flags & SYN == 0 {
            return;
        }
        self.take_syn(h);
        if ack_ok {
            self.snd_una = h.ack;
            self.stalled_since = None;
            self.snd_wl2 = h.ack;
            self.state = State::Established;
            self.changed = true;
            self.rexmit_at = None;
            self.retries = 0;
            if let Some((_, at)) = self.rtt_sample.take() {
                self.measured(now.saturating_sub(at));
            }
            self.ack_now = true;
        } else {
            // Both ends opened at once.
            self.state = State::SynRcvd;
            self.syn_pending = true;
            self.rexmit_at = None;
        }
    }

    fn measured(&mut self, r: u64) {
        if self.srtt == 0 {
            self.srtt = r.max(1);
            self.rttvar = r / 2;
        } else {
            self.rttvar = (3 * self.rttvar + self.srtt.abs_diff(r)) / 4;
            self.srtt = (7 * self.srtt + r) / 8;
        }
        self.rto = (self.srtt + (4 * self.rttvar).max(MS)).clamp(RTO_MIN, RTO_MAX);
    }

    /// The acknowledgment and the window of a segment. `None` when the
    /// segment is to be dropped.
    /// Sends the segment at `seq` again.
    fn resend(&mut self, seq: u32) {
        self.rexmit_one = true;
        self.rexmit_seq = seq;
        self.rexmit_next = seq.wrapping_add(self.mss as u32);
        self.total_retrans += 1;
    }

    /// In a recovery, sends again the first segment of the next hole the
    /// selective acknowledgments of `h` show, past what was sent again
    /// already (RFC 6675, simplified: the peer's latest blocks stand for
    /// the scoreboard). Whether there was one.
    fn next_hole(&mut self, h: &Tcp) -> bool {
        if !self.sack_ok {
            return false;
        }
        let n = usize::from(h.opts.sacks).min(h.opts.sack.len());
        let mut blocks = h.opts.sack;
        let blocks = &mut blocks[..n];
        blocks.sort_unstable_by_key(|a| a.0.wrapping_sub(h.ack));
        let mut at = if lt(self.rexmit_next, h.ack) {
            h.ack
        } else {
            self.rexmit_next
        };
        for &(left, right) in blocks.iter() {
            // A block must lie in what was sent and not acknowledged.
            if !(lt(h.ack, left) && lt(left, right) && le(right, self.snd_max)) {
                continue;
            }
            if lt(at, left) {
                self.resend(at);
                // Not past the hole: the block after it arrived.
                if lt(left, self.rexmit_next) {
                    self.rexmit_next = left;
                }
                return true;
            }
            if lt(at, right) {
                at = right;
            }
        }
        false
    }

    fn input_ack(&mut self, h: &Tcp, len: usize, now: u64) -> Option<usize> {
        if lt(self.snd_max, h.ack) {
            // It acknowledges what was never sent.
            self.ack_now = true;
            return None;
        }
        if lt(h.ack, self.snd_una) {
            return Some(0);
        }
        let mut window_changed = false;
        if lt(self.snd_wl1, h.seq) || (self.snd_wl1 == h.seq && le(self.snd_wl2, h.ack)) {
            let wnd = usize::from(h.window) << self.snd_wscale;
            window_changed = wnd != self.snd_wnd;
            if wnd > self.snd_wnd {
                self.changed = true;
                if self.snd_wnd == 0 {
                    // The window opened: that was what was waited for.
                    self.stalled_since = None;
                }
            }
            self.snd_wnd = wnd;
            self.max_wnd = self.max_wnd.max(wnd);
            self.snd_wl1 = h.seq;
            self.snd_wl2 = h.ack;
        }
        if h.ack == self.snd_una {
            let outstanding = self.snd_una != self.snd_max;
            // A shut window answers every probe with the same number:
            // that is not a loss.
            let open = self.snd_wnd > 0;
            if len == 0 && !window_changed && outstanding && open && h.flags & FIN == 0 {
                self.dupacks += 1;
                if self.dupacks == 3 && !self.in_recovery {
                    let flight = self.snd_max.wrapping_sub(self.snd_una) as usize;
                    self.ssthresh = (flight / 2).max(2 * self.mss);
                    self.cwnd = self.ssthresh + 3 * self.mss;
                    self.in_recovery = true;
                    self.recover = self.snd_max;
                    self.resend(self.snd_una);
                    self.rtt_sample = None;
                } else if self.in_recovery && !self.next_hole(h) {
                    // A segment left the network: one may go in its
                    // place, a hole the peer reported first.
                    self.cwnd = (self.cwnd + self.mss).min(CWND_MAX);
                }
            }
            return Some(0);
        }

        let acked = h.ack.wrapping_sub(self.snd_una) as usize;
        if let Some((seq, at)) = self.rtt_sample
            && lt(seq, h.ack)
        {
            self.rtt_sample = None;
            self.measured(now.saturating_sub(at));
        }
        self.snd_una = h.ack;
        self.stalled_since = None;
        if lt(self.snd_nxt, self.snd_una) {
            self.snd_nxt = self.snd_una;
        }
        self.retries = 0;
        if self.srtt != 0 {
            self.rto = (self.srtt + (4 * self.rttvar).max(MS)).clamp(RTO_MIN, RTO_MAX);
        }
        let data = (h.ack.wrapping_sub(self.buf_seq) as usize).min(self.queued);
        let data = if lt(h.ack, self.buf_seq) { 0 } else { data };
        self.buf_seq = self.buf_seq.wrapping_add(data as u32);
        // Not a change the owner is told of here: it hears how much was
        // acknowledged from what `input` returns, and knows better whether
        // the room that makes is worth waking a writer for.
        self.queued -= data;

        if self.in_recovery {
            if le(self.recover, h.ack) && self.next_hole(h) {
                // Everything lost before the recovery began is repaired,
                // and the peer reports a hole in what was sent during
                // it. With the window full no more duplicates may come to
                // say so, and only the timer would: the recovery goes on.
                self.recover = self.snd_max;
                self.cwnd = self.ssthresh;
            } else if le(self.recover, h.ack) {
                self.cwnd = self.ssthresh;
                self.in_recovery = false;
                self.dupacks = 0;
            } else {
                // A partial acknowledgment: the next hole, the one at the
                // acknowledgment if the peer reports none and it was not
                // sent again yet.
                if !self.next_hole(h) && le(self.rexmit_next, h.ack) {
                    self.resend(h.ack);
                }
                self.cwnd = self.cwnd.saturating_sub(acked).max(self.mss) + self.mss;
            }
        } else {
            self.dupacks = 0;
            if self.cwnd < self.ssthresh {
                self.cwnd = (self.cwnd + acked).min(CWND_MAX);
            } else {
                self.ca_acked += acked;
                if self.ca_acked >= self.cwnd {
                    self.ca_acked -= self.cwnd;
                    self.cwnd = (self.cwnd + self.mss).min(CWND_MAX);
                }
            }
        }
        self.rexmit_at = (self.snd_una != self.snd_max).then_some(now + self.rto);

        // Was it the FIN that was acknowledged?
        if self.fin_queued && self.queued == 0 && self.snd_una == self.data_end().wrapping_add(1) {
            self.changed = true;
            match self.state {
                State::FinWait1 => self.state = State::FinWait2,
                State::Closing => {
                    self.state = State::TimeWait;
                    self.timewait_at = Some(now + TIME_WAIT);
                }
                State::LastAck => self.end(None),
                _ => {}
            }
        }
        Some(data)
    }
}

/// The reset that answers a segment no connection is there for
/// (RFC 9293, 3.10.7.1). `None` for a segment that is itself a reset.
pub fn reset_for(h: &Tcp, len: usize) -> Option<Tcp> {
    if h.flags & RST != 0 {
        return None;
    }
    let mut reply = Tcp {
        src: h.dst,
        dst: h.src,
        ..Tcp::default()
    };
    if h.flags & ACK != 0 {
        reply.seq = h.ack;
        reply.flags = RST;
    } else {
        let seg_len = len as u32 + u32::from(h.flags & SYN != 0) + u32::from(h.flags & FIN != 0);
        reply.ack = h.seq.wrapping_add(seg_len);
        reply.flags = RST | ACK;
    }
    Some(reply)
}

#[cfg(test)]
mod tests;
