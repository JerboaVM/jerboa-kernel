//! Frames from the wire: whatever arrives, the readers answer or refuse,
//! and what they accept reads the same once written again.
#![no_main]

use jk_core::net::wire::{
    ARP_LEN, Arp, ETH_ARP, ETH_IP4, Eth, IP4_LEN, Ipv4, PROTO_TCP, PROTO_UDP, Tcp, UDP_LEN, Udp,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((eth, rest)) = Eth::parse(data) else {
        return;
    };
    let mut again = [0u8; 14];
    eth.write(&mut again);
    assert_eq!(again, data[..14]);
    match eth.kind {
        ETH_ARP => {
            if let Some(arp) = Arp::parse(rest) {
                let mut out = [0u8; ARP_LEN];
                arp.write(&mut out);
                assert_eq!(Arp::parse(&out), Some(arp));
            }
        }
        ETH_IP4 => {
            let Some((ip, payload)) = Ipv4::parse(rest) else {
                return;
            };
            assert!(ip.header_len >= IP4_LEN && ip.total_len <= rest.len());
            assert_eq!(payload.len(), ip.total_len - ip.header_len);
            // The header alone reads the same as with the rest behind it.
            assert_eq!(Ipv4::header(&rest[..ip.header_len], rest.len()), Some(ip));
            match ip.proto {
                PROTO_TCP => {
                    let Some((tcp, body)) = Tcp::parse(payload) else {
                        return;
                    };
                    assert!(body.len() <= payload.len() - 20);
                    let mut out = vec![0u8; tcp.header_len()];
                    tcp.write(&mut out);
                    let (back, rest) = Tcp::parse(&out).expect("what was written reads");
                    assert!(rest.is_empty());
                    assert_eq!(back, tcp);
                }
                PROTO_UDP => {
                    let Some((udp, body)) = Udp::parse(payload) else {
                        return;
                    };
                    assert_eq!(body.len(), udp.len - UDP_LEN);
                    let mut out = [0u8; UDP_LEN];
                    udp.write(&mut out);
                    assert_eq!(Udp::header(&out, udp.len), Some(udp));
                }
                _ => {}
            }
        }
        _ => {}
    }
});
