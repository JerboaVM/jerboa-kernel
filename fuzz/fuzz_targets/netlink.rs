//! Requests on a netlink socket, as a program could send them.
//!
//! Whatever the bytes, the answer is a list of datagrams each made of
//! whole netlink messages, and there are not more of them than the
//! requests could ask for.
#![no_main]

use jk_core::netlink::{Link, answer};
use libfuzzer_sys::fuzz_target;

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

fuzz_target!(|data: &[u8]| {
    let links = links();
    let replies = answer(data, &links, 4242);
    // A request of at least a header each, and each answered by at most a
    // message per link and route, an error or an acknowledgement, and
    // the end of a dump.
    let requests = data.len() / 16 + 1;
    assert!(replies.len() <= requests * (2 * links.len() + 3));
    for reply in &replies {
        let mut rest = &reply[..];
        assert!(!rest.is_empty());
        while !rest.is_empty() {
            assert!(rest.len() >= 16, "a piece of a header");
            let len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
            assert!(
                len >= 16 && len <= rest.len(),
                "a length that is not the message's"
            );
            let step = len.next_multiple_of(4).min(rest.len());
            rest = &rest[step..];
        }
    }
});
