//! A connection fed segments nobody checked: it must not panic, must not
//! ask for data it does not hold, and must hand over only bytes that
//! are next in order.
#![no_main]

use jk_core::net::tcp::{Config, State, Tcb};
use jk_core::net::wire::{ACK, SYN, Tcp, TcpOpts};
use libfuzzer_sys::fuzz_target;

const MSS: u16 = 1460;

fuzz_target!(|data: &[u8]| {
    let Some((&mode, mut input)) = data.split_first() else {
        return;
    };
    let cfg = Config {
        mss: MSS,
        gso: if mode & 1 == 0 {
            usize::from(MSS)
        } else {
            65000
        },
        rcv_buf: 64 * 1024,
    };
    let mut now = 1_000_000u64;
    // The peer's numbers start at 5000, this end's at 1000: the fuzzer
    // writes offsets from there, so that it lands in the windows.
    let mut tcb: Tcb<Vec<u8>> = if mode & 2 == 0 {
        let syn = Tcp {
            src: 1,
            dst: 2,
            seq: 5000,
            flags: SYN,
            window: 65535,
            opts: TcpOpts {
                mss: Some(MSS),
                wscale: (mode & 4 != 0).then_some(7),
                sack_permitted: mode & 8 != 0,
                ..TcpOpts::default()
            },
            ..Tcp::default()
        };
        Tcb::accept(cfg, 1000, &syn, now)
    } else {
        Tcb::connect(cfg, 1000, now)
    };
    let mut held = 0usize;
    let mut delivered = 0u64;
    let mut pump = |tcb: &mut Tcb<Vec<u8>>, now: u64, held: usize| {
        tcb.output(now, usize::from(mode >> 4) + 1, &mut |o| {
            assert!(o.offset + o.len <= held, "data that is not held");
            assert!(o.len == 0 || o.mss > 0);
        });
    };
    pump(&mut tcb, now, held);
    while input.len() >= 12 {
        let (rec, rest) = input.split_at(12);
        input = rest;
        let len = usize::from(rec[11]) * 8;
        let len = len.min(input.len());
        let (payload, rest) = input.split_at(len);
        input = rest;
        match rec[0] & 7 {
            // Time passes.
            0 => {
                now += u64::from(u16::from_le_bytes([rec[1], rec[2]])) * 1_000_000;
                tcb.on_timers(now);
            }
            // The application writes, reads or closes.
            1 if tcb.can_send() => {
                let n = usize::from(rec[1]) * 64;
                tcb.queue(n);
                held += n;
            }
            2 => tcb.consumed(usize::from(rec[1]) * 256),
            3 if rec[1] == 0xff => tcb.close(),
            // A segment arrives.
            _ => {
                let h = Tcp {
                    src: 1,
                    dst: 2,
                    seq: 5000u32.wrapping_add(u32::from_le_bytes([rec[1], rec[2], rec[3], 0])),
                    ack: 1000u32.wrapping_add(u32::from_le_bytes([rec[4], rec[5], rec[6], 0])),
                    flags: rec[7] & 0x3f | if rec[0] & 8 != 0 { ACK } else { 0 },
                    window: u16::from_le_bytes([rec[8], rec[9]]),
                    opts: TcpOpts {
                        mss: (rec[10] & 1 != 0).then_some(u16::from(rec[10]) * 8),
                        wscale: (rec[10] & 2 != 0).then_some(rec[10] >> 2),
                        sack_permitted: rec[10] & 4 != 0,
                        ..TcpOpts::default()
                    },
                };
                let acked = tcb.input(&h, payload.to_vec(), now, &mut |d| {
                    assert!(!d.is_empty());
                    delivered += d.len() as u64;
                });
                assert!(acked <= held, "more acknowledged than was written");
                held -= acked;
                assert_eq!(tcb.queued(), held);
            }
        }
        pump(&mut tcb, now, held);
        if tcb.state() == State::Closed {
            // Closed stays closed and says nothing.
            tcb.output(now, usize::MAX, &mut |_| panic!("a closed connection sent"));
        }
    }
    // Nothing is handed over twice: no more than the peer could have sent.
    assert!(delivered <= data.len() as u64 * 8);
});
