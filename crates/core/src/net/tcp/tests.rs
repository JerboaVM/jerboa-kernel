//! Two ends joined by a wire that can lose, repeat and reorder.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use std::vec;

use super::*;

const MSS: u16 = 1460;

struct End {
    tcb: Tcb<Vec<u8>>,
    /// What the application wrote and the peer has not acknowledged.
    tx: VecDeque<u8>,
    /// What arrived and the application has not read.
    rx: Vec<u8>,
    port: u16,
    /// The right edge of the window this end last advertised, once known.
    edge: Option<u32>,
    wscale_on: bool,
    sent: usize,
}

struct Packet {
    at: u64,
    to_b: bool,
    h: Tcp,
    data: Vec<u8>,
}

struct Net {
    a: End,
    b: End,
    now: u64,
    wire: Vec<Packet>,
    rng: u64,
    /// Out of a thousand packets.
    loss: u64,
    dup: u64,
    reorder: u64,
    /// Called for each packet about to travel; `false` loses it.
    #[allow(clippy::type_complexity, reason = "one closure, used once")]
    filter: Option<Box<dyn FnMut(bool, &Tcp, &[u8]) -> bool>>,
    packets: usize,
}

use std::boxed::Box;

fn cfg() -> Config {
    Config {
        mss: MSS,
        gso: usize::from(MSS),
        rcv_buf: 256 * 1024,
    }
}

impl Net {
    /// `a` connects to `b`, which accepts when the SYN arrives.
    fn new(ca: Config, cb: Config) -> Net {
        let end = |tcb, port| End {
            tcb,
            tx: VecDeque::new(),
            rx: Vec::new(),
            port,
            edge: None,
            wscale_on: false,
            sent: 0,
        };
        let mut b = Tcb::connect(cb, 9000, 0);
        // A placeholder until the SYN arrives.
        b.end(None);
        Net {
            a: end(Tcb::connect(ca, 1000, 0), 1),
            b: end(b, 2),
            now: 0,
            wire: Vec::new(),
            rng: 0x9e37_79b9_7f4a_7c15,
            loss: 0,
            dup: 0,
            reorder: 0,
            filter: None,
            packets: 0,
        }
    }

    fn rand(&mut self, n: u64) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng % n
    }

    fn flush(&mut self, from_a: bool) {
        let now = self.now;
        let mut outs = Vec::new();
        let end = if from_a { &mut self.a } else { &mut self.b };
        end.tcb.output(now, usize::MAX, &mut |o| outs.push(*o));
        for o in outs {
            let end = if from_a { &mut self.a } else { &mut self.b };
            assert!(o.offset + o.len <= end.tx.len(), "data that is not held");
            let data: Vec<u8> = end.tx.iter().skip(o.offset).take(o.len).copied().collect();
            let scaled = o.flags & SYN == 0 && end.wscale_on;
            let shift = if scaled { WSCALE } else { 0 };
            if o.flags & ACK != 0 || o.flags & SYN != 0 {
                end.edge = Some(o.ack.wrapping_add(u32::from(o.window) << shift));
            }
            let port = end.port;
            // Cut to the segment size, as a device with TSO would.
            let pieces: Vec<&[u8]> = if o.len > usize::from(o.mss) && o.mss > 0 {
                data.chunks(usize::from(o.mss)).collect()
            } else {
                vec![&data[..]]
            };
            let last = pieces.len() - 1;
            let mut seq = o.seq;
            for (i, piece) in pieces.iter().enumerate() {
                let mut flags = o.flags;
                if i != last {
                    flags &= !(FIN | PSH);
                }
                let h = Tcp {
                    src: port,
                    dst: 3 - port,
                    seq,
                    ack: o.ack,
                    flags,
                    window: o.window,
                    opts: o.opts,
                };
                seq = seq.wrapping_add(piece.len() as u32);
                self.travel(from_a, h, piece.to_vec());
            }
        }
    }

    fn travel(&mut self, from_a: bool, h: Tcp, data: Vec<u8>) {
        self.packets += 1;
        if from_a {
            self.a.sent += 1;
        } else {
            self.b.sent += 1;
        }
        if let Some(f) = &mut self.filter
            && !f(from_a, &h, &data)
        {
            return;
        }
        if self.rand(1000) < self.loss {
            return;
        }
        let copies = if self.rand(1000) < self.dup { 2 } else { 1 };
        for _ in 0..copies {
            let late = if self.rand(1000) < self.reorder {
                self.rand(5) * MS
            } else {
                0
            };
            self.wire.push(Packet {
                at: self.now + MS / 2 + late,
                to_b: from_a,
                h,
                data: data.clone(),
            });
        }
    }

    fn deliver(&mut self, p: Packet) {
        let now = self.now;
        if p.to_b && self.b.tcb.state() == State::Closed && p.h.flags == SYN && self.b.rx.is_empty()
        {
            let c = self.b.tcb.cfg;
            self.b.tcb = Tcb::accept(c, 9000, &p.h, now);
            self.b.wscale_on = p.h.opts.wscale.is_some();
            self.a.wscale_on = self.b.wscale_on;
            return;
        }
        let end = if p.to_b { &mut self.b } else { &mut self.a };
        if end.tcb.state() == State::Closed {
            // Nobody there: the answer is a reset.
            if let Some(r) = reset_for(&p.h, p.data.len()) {
                self.travel(!p.to_b, r, Vec::new());
            }
            return;
        }
        if let (Some(edge), false) = (end.edge, p.data.is_empty()) {
            let past = p.h.seq.wrapping_add(p.data.len() as u32).wrapping_sub(edge) as i32;
            assert!(past <= 1, "{past} bytes beyond the window that was offered");
        }
        let rx = &mut end.rx;
        let to_b = p.to_b;
        let acked = end
            .tcb
            .input(&p.h, p.data, now, &mut |d| rx.extend_from_slice(&d));
        end.tx.drain(..acked);
        // Each segment is answered on its own, as the kernel does: three
        // acknowledgments of the same byte are how a loss is noticed.
        self.flush(!to_b);
    }

    /// Runs until nothing is left to happen or `until` passes.
    fn run(&mut self, until: u64) {
        loop {
            self.flush(true);
            self.flush(false);
            let due: Vec<usize> = (0..self.wire.len())
                .filter(|&i| self.wire[i].at <= self.now)
                .collect();
            if !due.is_empty() {
                // In the order they were due, which is not always the
                // order they were sent.
                let mut taken: Vec<Packet> = Vec::new();
                for i in due.into_iter().rev() {
                    taken.push(self.wire.remove(i));
                }
                // Removed from the back: turned round, packets due at the
                // same time keep the order they were sent in.
                taken.reverse();
                taken.sort_by_key(|p| p.at);
                for p in taken {
                    self.deliver(p);
                }
                continue;
            }
            let next = self
                .wire
                .iter()
                .map(|p| p.at)
                .chain(self.a.tcb.deadline())
                .chain(self.b.tcb.deadline())
                .min();
            match next {
                Some(t) if t <= until => {
                    self.now = self.now.max(t);
                    self.a.tcb.on_timers(self.now);
                    self.b.tcb.on_timers(self.now);
                }
                _ => {
                    self.now = until;
                    return;
                }
            }
        }
    }

    fn secs(&mut self, s: u64) {
        let until = self.now + s * 1000 * MS;
        self.run(until);
    }

    fn established() -> Net {
        let mut n = Net::new(cfg(), cfg());
        n.secs(1);
        assert_eq!(n.a.tcb.state(), State::Established);
        assert_eq!(n.b.tcb.state(), State::Established);
        n
    }
}

fn write(end: &mut End, data: &[u8]) {
    end.tx.extend(data);
    end.tcb.queue(data.len());
}

fn read(end: &mut End) -> Vec<u8> {
    let data = core::mem::take(&mut end.rx);
    end.tcb.consumed(data.len());
    data
}

fn pattern(n: usize, salt: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add((i >> 8) as u8) ^ salt)
        .collect()
}

#[test]
fn handshake_data_both_ways_and_close() {
    let mut n = Net::established();
    assert_eq!(n.packets, 3, "SYN, SYN+ACK, ACK");
    write(&mut n.a, b"hello");
    write(&mut n.b, b"world!");
    n.secs(1);
    assert_eq!(read(&mut n.b), b"hello");
    assert_eq!(read(&mut n.a), b"world!");
    n.a.tcb.close();
    n.secs(1);
    assert_eq!(n.a.tcb.state(), State::FinWait2);
    assert_eq!(n.b.tcb.state(), State::CloseWait);
    assert!(n.b.tcb.peer_closed());
    // Half closed: the other way still works.
    write(&mut n.b, b"late");
    n.secs(1);
    assert_eq!(read(&mut n.a), b"late");
    n.b.tcb.close();
    n.secs(1);
    assert_eq!(n.b.tcb.state(), State::Closed);
    assert_eq!(n.a.tcb.state(), State::TimeWait);
    n.secs(3);
    assert_eq!(n.a.tcb.state(), State::Closed);
    assert_eq!(n.a.tcb.error(), None);
}

fn transfer(n: &mut Net, size: usize) {
    let to_b = pattern(size, 1);
    let to_a = pattern(size / 2, 2);
    write(&mut n.a, &to_b);
    write(&mut n.b, &to_a);
    let mut got_b = Vec::new();
    let mut got_a = Vec::new();
    for _ in 0..4000 {
        let until = n.now + 50 * MS;
        n.run(until);
        got_b.extend(read(&mut n.b));
        got_a.extend(read(&mut n.a));
        if got_b.len() == to_b.len() && got_a.len() == to_a.len() {
            break;
        }
    }
    assert_eq!(got_b.len(), to_b.len(), "all of it arrived");
    assert!(got_b == to_b, "and as it was sent");
    assert!(got_a == to_a);
    n.a.tcb.close();
    n.b.tcb.close();
    n.secs(400);
    assert_eq!(n.a.tcb.state(), State::Closed);
    assert_eq!(n.b.tcb.state(), State::Closed);
    assert_eq!(n.a.tcb.error(), None);
    assert_eq!(n.b.tcb.error(), None);
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn a_megabyte_over_a_clean_wire() {
    let mut n = Net::established();
    transfer(&mut n, 1 << 20);
    // Nothing was lost, so nothing waited for a timer: well under the
    // seconds a retransmission would have cost, plus the close.
    assert!(n.packets < 3000, "{} packets", n.packets);
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn data_survives_loss_repeats_and_reordering() {
    for seed in 1..=8u64 {
        let mut n = Net::established();
        n.rng = seed.wrapping_mul(0x2545_f491_4f6c_dd1d);
        n.loss = 50;
        n.dup = 30;
        n.reorder = 200;
        transfer(&mut n, 200_000);
    }
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn segments_larger_than_the_segment_size_are_cut_by_who_sends() {
    let mut big = cfg();
    big.gso = 65535;
    let mut n = Net::new(big, big);
    n.secs(1);
    let mut largest = 0;
    let seen = std::rc::Rc::new(core::cell::Cell::new(0usize));
    let s = seen.clone();
    n.filter = Some(Box::new(move |_, _, d| {
        s.set(s.get().max(d.len()));
        true
    }));
    transfer(&mut n, 1 << 20);
    largest = largest.max(seen.get());
    assert_eq!(
        largest,
        usize::from(MSS),
        "the wire never saw more than a segment"
    );
}

#[test]
fn one_lost_segment_is_sent_again_without_waiting_for_the_timer() {
    let mut n = Net::established();
    let mut dropped = false;
    n.filter = Some(Box::new(move |from_a, h, d| {
        // The fifth segment of data, the first time it goes.
        if from_a && !dropped && !d.is_empty() && h.seq == 1001 + 4 * u32::from(MSS) {
            dropped = true;
            return false;
        }
        true
    }));
    write(&mut n.a, &pattern(100_000, 3));
    let start = n.now;
    for _ in 0..100 {
        let until = n.now + 10 * MS;
        n.run(until);
        if n.b.rx.len() == 100_000 {
            break;
        }
    }
    assert_eq!(n.b.rx, pattern(100_000, 3));
    assert!(n.now - start < RTO_MIN, "took {} ms", (n.now - start) / MS);
}

#[test]
fn a_connection_to_nobody_is_refused() {
    let mut n = Net::new(cfg(), cfg());
    // `b` never accepts: every SYN is answered with a reset.
    n.filter = Some(Box::new(|_, _, _| true));
    n.flush(true);
    let p = n.wire.pop().unwrap();
    let r = reset_for(&p.h, 0).unwrap();
    assert_eq!(r.flags, RST | ACK);
    n.a.tcb.input(&r, Vec::new(), 1, &mut |_| {});
    assert_eq!(n.a.tcb.state(), State::Closed);
    assert_eq!(n.a.tcb.take_error(), Some(Error::Refused));
    assert_eq!(n.a.tcb.take_error(), None);
}

#[test]
fn a_lost_syn_and_a_lost_answer_are_sent_again() {
    let mut n = Net::new(cfg(), cfg());
    let mut count = 0;
    n.filter = Some(Box::new(move |_, h, _| {
        // The first SYN and the first SYN+ACK.
        if h.flags & SYN != 0 {
            count += 1;
            return count == 2 || count > 3;
        }
        true
    }));
    n.secs(10);
    assert_eq!(n.a.tcb.state(), State::Established);
    assert_eq!(n.b.tcb.state(), State::Established);
    write(&mut n.a, b"x");
    n.secs(1);
    assert_eq!(n.b.rx, b"x");
}

#[test]
fn a_peer_that_never_answers_ends_the_attempt() {
    let mut n = Net::new(cfg(), cfg());
    n.filter = Some(Box::new(|_, _, _| false));
    n.secs(200);
    assert_eq!(n.a.tcb.state(), State::Closed);
    assert_eq!(n.a.tcb.error(), Some(Error::TimedOut));
    assert_eq!(n.a.sent, 1 + SYN_RETRIES as usize);
}

#[test]
fn a_peer_that_vanishes_ends_the_connection() {
    let mut n = Net::established();
    n.filter = Some(Box::new(|_, _, _| false));
    write(&mut n.a, b"anyone?");
    n.secs(2000);
    assert_eq!(n.a.tcb.error(), Some(Error::TimedOut));
    assert_eq!(n.a.tcb.state(), State::Closed);
}

#[test]
fn a_reader_that_stops_stops_the_writer_and_no_more() {
    let mut small = cfg();
    small.rcv_buf = 16 * 1024;
    let mut n = Net::new(cfg(), small);
    n.secs(1);
    let data = pattern(100_000, 5);
    write(&mut n.a, &data);
    n.secs(30);
    // The window is full and stays full: the writer is asking, not dead.
    // Full to within what is not worth a segment.
    assert!(n.b.rx.len() > 16 * 1024 - usize::from(MSS) && n.b.rx.len() <= 16 * 1024);
    assert_eq!(n.a.tcb.state(), State::Established);
    n.secs(3000);
    assert_eq!(
        n.a.tcb.state(),
        State::Established,
        "a shut window is not a dead peer"
    );
    // The reader comes back, and the news of it is lost once.
    let mut lost = false;
    n.filter = Some(Box::new(move |from_a, h, _| {
        if !from_a && h.window > 0 && !lost {
            lost = true;
            return false;
        }
        true
    }));
    let mut got = Vec::new();
    for _ in 0..3000 {
        got.extend(read(&mut n.b));
        if got.len() == data.len() {
            break;
        }
        let until = n.now + 100 * MS;
        n.run(until);
    }
    assert!(got == data);
}

#[test]
fn small_writes_wait_for_the_acknowledgment_unless_told_not_to() {
    let mut n = Net::established();
    let before = n.a.sent;
    write(&mut n.a, b"a");
    n.flush(true);
    write(&mut n.a, b"b");
    n.flush(true);
    write(&mut n.a, b"c");
    n.flush(true);
    assert_eq!(n.a.sent - before, 1, "the second and third wait");
    n.secs(1);
    assert_eq!(n.b.rx, b"abc");
    assert_eq!(n.a.sent - before, 2, "and travel together");

    n.a.tcb.set_nodelay(true);
    let before = n.a.sent;
    write(&mut n.a, b"d");
    n.flush(true);
    write(&mut n.a, b"e");
    n.flush(true);
    assert_eq!(n.a.sent - before, 2);
}

#[test]
fn a_reset_must_be_exact() {
    let mut n = Net::established();
    let rcv = n.a.tcb.rcv_nxt;
    let rst = |seq| Tcp {
        src: 2,
        dst: 1,
        seq,
        flags: RST,
        ..Tcp::default()
    };
    // In the window, not where the connection is: answered, not obeyed.
    n.a.tcb
        .input(&rst(rcv.wrapping_add(100)), Vec::new(), n.now, &mut |_| {});
    assert_eq!(n.a.tcb.state(), State::Established);
    let before = n.a.sent;
    n.flush(true);
    assert_eq!(n.a.sent - before, 1, "a challenge");
    // Outside the window: ignored.
    n.a.tcb
        .input(&rst(rcv.wrapping_sub(5)), Vec::new(), n.now, &mut |_| {});
    assert_eq!(n.a.tcb.state(), State::Established);
    n.a.tcb.input(&rst(rcv), Vec::new(), n.now, &mut |_| {});
    assert_eq!(n.a.tcb.state(), State::Closed);
    assert_eq!(n.a.tcb.error(), Some(Error::Reset));
}

#[test]
fn an_acknowledgment_of_what_was_never_sent_changes_nothing() {
    let mut n = Net::established();
    write(&mut n.a, b"abc");
    n.flush(true);
    let h = Tcp {
        src: 2,
        dst: 1,
        seq: n.a.tcb.rcv_nxt,
        ack: n.a.tcb.snd_max.wrapping_add(1000),
        flags: ACK,
        window: 100,
        ..Tcp::default()
    };
    assert_eq!(n.a.tcb.input(&h, Vec::new(), n.now, &mut |_| {}), 0);
    assert_eq!(n.a.tcb.queued(), 3);
}

#[test]
fn both_ends_closing_at_once() {
    let mut n = Net::established();
    n.a.tcb.close();
    n.b.tcb.close();
    n.secs(1);
    assert_eq!(n.a.tcb.state(), State::TimeWait);
    assert_eq!(n.b.tcb.state(), State::TimeWait);
    n.secs(3);
    assert_eq!(n.a.tcb.state(), State::Closed);
    assert_eq!(n.b.tcb.state(), State::Closed);
}

#[test]
fn abort_resets_the_peer() {
    let mut n = Net::established();
    n.a.tcb.abort();
    n.secs(1);
    assert_eq!(n.b.tcb.state(), State::Closed);
    assert_eq!(n.b.tcb.error(), Some(Error::Reset));
    assert_eq!(n.a.tcb.error(), None);
}

#[test]
fn data_for_an_application_that_is_gone_is_reset() {
    let mut n = Net::established();
    n.a.tcb.close();
    n.a.tcb.orphan();
    n.secs(1);
    write(&mut n.b, b"too late");
    n.secs(1);
    assert_eq!(n.b.tcb.error(), Some(Error::Reset));
    assert_eq!(n.a.tcb.state(), State::Closed);
}

#[test]
fn keepalive_notices_a_dead_peer_and_not_a_quiet_one() {
    let mut n = Net::established();
    let k = Keepalive {
        idle: 10_000 * MS,
        interval: 1000 * MS,
        count: 3,
    };
    n.a.tcb.set_keepalive(Some(k));
    n.secs(60);
    assert_eq!(
        n.a.tcb.state(),
        State::Established,
        "the quiet peer answered"
    );
    assert!(n.a.sent > 4);
    n.filter = Some(Box::new(|from_a, _, _| from_a));
    n.secs(20);
    assert_eq!(n.a.tcb.error(), Some(Error::TimedOut));
}

#[test]
fn a_user_timeout_bounds_how_long_data_goes_unanswered() {
    let mut n = Net::established();
    n.a.tcb.set_user_timeout(Some(3000 * MS));
    // Data that is acknowledged, for longer than that: nothing happens.
    for _ in 0..10 {
        write(&mut n.a, b"hello");
        n.secs(1);
    }
    assert_eq!(n.a.tcb.state(), State::Established);
    // Nor when there is nothing on its way.
    n.filter = Some(Box::new(|from_a, _, _| from_a));
    n.secs(10);
    assert_eq!(n.a.tcb.state(), State::Established);
    write(&mut n.a, b"lost");
    n.secs(2);
    assert_eq!(n.a.tcb.state(), State::Established);
    n.secs(2);
    assert_eq!(n.a.tcb.error(), Some(Error::TimedOut));
}

#[test]
fn a_user_timeout_starts_again_when_data_gets_through() {
    let mut n = Net::established();
    n.a.tcb.set_user_timeout(Some(3000 * MS));
    n.filter = Some(Box::new(|from_a, _, _| from_a));
    write(&mut n.a, b"late");
    n.secs(1);
    n.filter = None;
    n.secs(2);
    assert_eq!(read(&mut n.b), b"late");
    n.filter = Some(Box::new(|from_a, _, _| from_a));
    write(&mut n.a, b"late again");
    n.secs(2);
    assert_eq!(n.a.tcb.state(), State::Established);
}

#[test]
fn a_user_timeout_longer_than_the_tries_outlasts_them() {
    let mut n = Net::established();
    n.a.tcb.set_user_timeout(Some(3_600_000 * MS));
    n.filter = Some(Box::new(|from_a, _, _| from_a));
    write(&mut n.a, b"lost");
    n.secs(3000);
    assert_eq!(n.a.tcb.state(), State::Established);
    n.secs(700);
    assert_eq!(n.a.tcb.error(), Some(Error::TimedOut));
}

#[test]
fn a_user_timeout_counts_for_keepalive_instead_of_the_probes() {
    let mut n = Net::established();
    n.a.tcb.set_keepalive(Some(Keepalive {
        idle: 1000 * MS,
        interval: 1000 * MS,
        count: 1,
    }));
    n.a.tcb.set_user_timeout(Some(8000 * MS));
    n.filter = Some(Box::new(|from_a, _, _| from_a));
    n.secs(6);
    assert_eq!(n.a.tcb.state(), State::Established);
    n.secs(4);
    assert_eq!(n.a.tcb.error(), Some(Error::TimedOut));
}

#[test]
fn an_attempt_gives_up_after_the_tries_it_was_told() {
    let mut n = Net::new(cfg(), cfg());
    n.a.tcb.set_syn_retries(1);
    n.filter = Some(Box::new(|from_a, _, _| from_a));
    n.secs(2);
    assert_eq!(n.a.tcb.state(), State::SynSent);
    n.secs(2);
    assert_eq!(n.a.tcb.error(), Some(Error::TimedOut));
}

#[test]
fn pieces_beyond_a_hole_are_bounded() {
    let mut n = Net::established();
    let base = n.b.tcb.rcv_nxt;
    // As many as the buffer holds full segments: tiny pieces do not get
    // more.
    let bound = cfg().rcv_buf / usize::from(MSS);
    assert!(bound > OOO_MIN);
    for i in 0..(bound as u32 * 3) {
        let h = Tcp {
            src: 1,
            dst: 2,
            seq: base.wrapping_add(10 + i * 20),
            ack: n.b.tcb.snd_nxt,
            flags: ACK,
            window: 1000,
            ..Tcp::default()
        };
        n.b.tcb.input(&h, vec![7u8; 10], n.now, &mut |_| {
            panic!("nothing is in order")
        });
    }
    assert_eq!(n.b.tcb.ooo.len(), bound);
    // The answer names the ranges held.
    let mut acks = Vec::new();
    n.b.tcb.output(n.now, usize::MAX, &mut |o| acks.push(*o));
    assert_eq!(acks.len(), 1);
    assert_eq!(acks[0].opts.sacks, 3);
    assert_eq!(
        acks[0].opts.sack[0],
        (base.wrapping_add(10), base.wrapping_add(20))
    );
    // The hole is filled: what follows it in order is handed over.
    let h = Tcp {
        src: 1,
        dst: 2,
        seq: base,
        ack: n.b.tcb.snd_nxt,
        flags: ACK,
        window: 1000,
        ..Tcp::default()
    };
    let mut got = 0;
    n.b.tcb
        .input(&h, vec![1u8; 20], n.now, &mut |d| got += d.len());
    assert_eq!(
        got, 20,
        "the ten that fill the hole and the ten that waited next to it"
    );
}

#[test]
fn sequence_numbers_wrap() {
    let mut n = Net::new(cfg(), cfg());
    n.a.tcb = Tcb::connect(cfg(), u32::MAX - 5000, 0);
    n.secs(1);
    assert_eq!(n.a.tcb.state(), State::Established);
    transfer(&mut n, 100_000);
}

#[test]
fn no_more_is_sent_than_whoever_sends_has_room_for() {
    let mut n = Net::established();
    write(&mut n.a, &pattern(20_000, 9));
    let mut outs = Vec::new();
    assert!(
        n.a.tcb.output(n.now, 2, &mut |o| outs.push(*o)),
        "stopped by the limit"
    );
    assert_eq!(outs.len(), 2);
    assert!(n.a.tcb.output(n.now, 0, &mut |o| outs.push(*o)));
    assert_eq!(outs.len(), 2);
    // An acknowledgment owed is not data: it goes whatever the limit.
    n.b.tcb.ack_now = true;
    let mut acks = 0;
    assert!(!n.b.tcb.output(n.now, 0, &mut |_| acks += 1));
    assert_eq!(acks, 1);
    // With room again the rest follows, in order.
    assert!(!n.a.tcb.output(n.now, usize::MAX, &mut |o| outs.push(*o)));
    let mut seq = 1001;
    for o in &outs {
        assert_eq!(o.seq, seq);
        seq += o.len as u32;
    }
    assert_eq!(
        seq,
        1001 + 10 * u32::from(MSS),
        "the first window: ten segments"
    );
}

#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn reading_what_is_left_after_both_closed_says_nothing_to_the_peer() {
    let mut n = Net::established();
    write(&mut n.a, &pattern(50_000, 4));
    n.a.tcb.close();
    n.secs(1);
    // `b` has all of it, unread, and closes too: for TCP the connection
    // is over, and `b` forgets it at once.
    n.b.tcb.close();
    n.secs(1);
    assert_eq!(n.b.tcb.state(), State::Closed);
    assert_eq!(n.a.tcb.state(), State::TimeWait);
    let before = n.b.sent;
    assert_eq!(read(&mut n.b).len(), 50_000);
    n.flush(false);
    assert_eq!(n.b.sent, before);

    // The other way round: the side that waits out late segments reads
    // late, and must not ask the side that is gone for more.
    let mut n = Net::established();
    write(&mut n.b, &pattern(300_000, 4));
    n.secs(1);
    n.a.tcb.close();
    n.secs(1);
    let mut got = read(&mut n.a).len();
    n.secs(1);
    n.b.tcb.close();
    n.secs(1);
    assert_eq!(n.b.tcb.state(), State::Closed);
    assert_eq!(n.a.tcb.state(), State::TimeWait);
    let before = n.a.sent;
    got += read(&mut n.a).len();
    n.flush(true);
    assert_eq!(got, 300_000);
    assert_eq!(n.a.sent, before, "no window update for a peer that closed");
    // And a reset that reaches it there ends it quietly.
    let rst = Tcp {
        src: 2,
        dst: 1,
        seq: n.a.tcb.rcv_nxt,
        flags: RST,
        ..Tcp::default()
    };
    n.a.tcb.input(&rst, Vec::new(), n.now, &mut |_| {});
    assert_eq!(n.a.tcb.state(), State::Closed);
    assert_eq!(n.a.tcb.error(), None);
}

#[test]
fn closing_before_the_answer_to_the_syn_is_acknowledged() {
    // Found by the fuzzer: the close left the handshake state, the
    // SYN+ACK was never repeated and the timer sent a byte from before
    // the first one written.
    let mut n = Net::new(cfg(), cfg());
    let mut answers = 0;
    n.filter = Some(Box::new(move |_, h, _| {
        if h.flags & (SYN | ACK) == SYN | ACK {
            answers += 1;
            return answers > 1;
        }
        true
    }));
    // The SYN arrives and is answered; the answer is lost.
    n.run(100 * MS);
    assert_eq!(n.b.tcb.state(), State::SynRcvd);
    n.b.tcb.close();
    n.secs(10);
    assert_eq!(n.a.tcb.state(), State::CloseWait);
    assert!(n.a.tcb.peer_closed());
    assert_eq!(n.b.tcb.state(), State::FinWait2);
    n.a.tcb.close();
    n.secs(5);
    assert_eq!(n.a.tcb.state(), State::Closed);
    assert_eq!(n.b.tcb.state(), State::Closed);
    assert_eq!(n.b.tcb.error(), None);
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

// iperf3 reads `struct tcp_info` after every interval and gives up on the
// test when the option is refused: what it reads is the connection's.
#[test]
fn tcp_info_describes_the_connection() {
    let mut n = Net::established();
    write(&mut n.a, &pattern(200_000, 4));
    n.secs(1);
    assert_eq!(read(&mut n.b).len(), 200_000);
    let b = n.a.tcb.info().encode();
    assert_eq!(b[0], 1, "ESTABLISHED");
    assert_eq!(b[1], 0, "not recovering");
    assert_eq!(u32_at(&b, 16), u32::from(MSS), "snd_mss");
    assert_eq!(u32_at(&b, 24), 0, "everything acknowledged");
    assert!(u32_at(&b, 68) > 0, "a round trip was measured");
    assert!(u32_at(&b, 8) >= u32_at(&b, 68), "rto covers the rtt");
    assert!(u32_at(&b, 80) >= 2, "cwnd in segments, grown");
    assert_eq!(u32_at(&b, 100), 0, "a clean wire sends nothing twice");
    assert_eq!(b[6] & 0xf, n.a.tcb.info().snd_wscale);
}

#[test]
fn tcp_info_counts_what_was_sent_again() {
    let mut n = Net::established();
    let mut dropped = 0;
    n.filter = Some(Box::new(move |from_a, h, d| {
        if from_a && dropped < 2 && !d.is_empty() && h.seq == 1001 + 4 * u32::from(MSS) {
            dropped += 1;
            return false;
        }
        true
    }));
    write(&mut n.a, &pattern(100_000, 5));
    n.secs(5);
    assert_eq!(read(&mut n.b), pattern(100_000, 5));
    let total = u32_at(&n.a.tcb.info().encode(), 100);
    assert!(total >= 2, "the segment went three times: {total}");
}

#[test]
fn tcp_info_of_a_listener_and_its_states() {
    let listening = Info::default().encode();
    assert_eq!(listening[0], 10, "LISTEN");
    let i = Info {
        state: Some(State::CloseWait),
        recovering: true,
        sack: true,
        snd_wscale: 7,
        rcv_wscale: 9,
        rto_ns: u64::MAX,
        ..Info::default()
    };
    let b = i.encode();
    assert_eq!(b.len(), 104);
    assert_eq!((b[0], b[1], b[5], b[6]), (8, 3, 0b110, 0x97));
    assert_eq!(
        u32_at(&b, 8),
        u32::MAX,
        "a time too long is clamped, not wrapped"
    );
}

// A queue on the way that holds so many packets and drops the rest, as a
// virtual switch's does: a large window loses runs of segments at once,
// and some of what is sent again during the recovery. The holes the peer
// reports are each sent again as acknowledgments come, never waiting for
// the timer: iperf3 between two VMs stood still for seconds at a time
// when they did.
#[test]
#[cfg_attr(miri, ignore = "minutes under Miri; runs natively")]
fn a_full_queue_on_the_way_costs_no_timeout() {
    for cap in [16usize, 64, 256] {
        let mut big = cfg();
        big.rcv_buf = 1 << 20;
        big.gso = 65535;
        let mut n = Net::new(big, big);
        n.secs(1);
        let clock = std::rc::Rc::new(core::cell::Cell::new(0u64));
        let c = clock.clone();
        let mut queued: Vec<u64> = Vec::new();
        n.filter = Some(Box::new(move |from_a, _, d| {
            if !from_a || d.is_empty() {
                return true;
            }
            let now = c.get();
            queued.retain(|&t| t > now);
            let room = queued.len() < cap;
            if room {
                queued.push(now + MS / 2);
            }
            room
        }));
        let total = 8 << 20;
        write(&mut n.a, &pattern(total, 7));
        let (start, mut last, mut got, mut worst) = (n.now, n.now, 0, 0);
        while got < total && n.now - start < 30_000 * MS {
            clock.set(n.now);
            let until = n.now + MS / 4;
            n.run(until);
            let r = read(&mut n.b).len();
            if r > 0 {
                worst = worst.max(n.now - last);
                last = n.now;
            }
            got += r;
        }
        assert_eq!(got, total, "queue of {cap}");
        assert!(
            n.a.tcb.info().total_retrans > 0,
            "the queue dropped nothing"
        );
        assert!(
            worst < RTO_MIN,
            "queue of {cap}: stood still {} ms",
            worst / MS
        );
    }
}

#[test]
fn window_rounding_never_retracts_rcv_adv() {
    let mut c = cfg();
    c.rcv_buf = 4096;
    let mut n = Net::new(c, c);
    n.secs(1);
    assert_eq!(n.b.tcb.rcv_wscale, WSCALE);
    const { assert!(WSCALE > 0) };

    // Send a first segment whose length leaves a non-multiple of `1 << WSCALE`
    // remaining in the initially advertised 4096-byte window, triggering an
    // ACK whose scaled window rounds down by `(1 << WSCALE) - 1` bytes.
    let step = 1usize << WSCALE;
    let initial_adv = n.b.tcb.rcv_adv;
    let start_seq = n.b.tcb.rcv_nxt;
    let initial_wnd = initial_adv.wrapping_sub(start_seq) as usize;
    assert_eq!(initial_wnd, 4096);

    // Case 1: partial remainder > step (e.g. 2095 bytes left, rounded down to 2048).
    let first = 2001usize;
    let mut seg1 = Tcp {
        src: n.a.port,
        dst: n.b.port,
        seq: start_seq,
        ack: n.b.tcb.snd_nxt,
        flags: ACK,
        window: 0xffff,
        opts: TcpOpts::default(),
    };
    let mut delivered = Vec::new();
    n.b.tcb.input(&seg1, vec![0x11; first], n.now, &mut |p| {
        delivered.extend(p)
    });
    assert_eq!(delivered.len(), first);
    // Calling window() must not pull rcv_adv back below initial_adv.
    let _ = n.b.tcb.window();
    assert_eq!(
        n.b.tcb.rcv_adv, initial_adv,
        "rcv_adv shrank after partial receive"
    );

    // Case 2: remainder < step (127 bytes left, scaled wire units == 0).
    let second = initial_wnd - first - (step - 1);
    seg1.seq = start_seq.wrapping_add(first as u32);
    n.b.tcb.input(&seg1, vec![0x22; second], n.now, &mut |p| {
        delivered.extend(p)
    });
    assert_eq!(delivered.len(), first + second);
    assert_eq!(n.b.tcb.window(), 0);
    assert_eq!(
        n.b.tcb.rcv_adv, initial_adv,
        "rcv_adv shrank when remaining promised window was smaller than 1 << WSCALE"
    );

    // An in-flight segment carrying the final `step - 1` (127) promised bytes
    // must be accepted in full without trimming.
    let tail = step - 1;
    seg1.seq = start_seq.wrapping_add((first + second) as u32);
    n.b.tcb
        .input(&seg1, vec![0x33; tail], n.now, &mut |p| delivered.extend(p));
    assert_eq!(
        delivered.len(),
        initial_wnd,
        "trailing promised bytes were trimmed"
    );
    assert_eq!(n.b.tcb.rcv_nxt, initial_adv);
}
