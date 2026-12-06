//! Packets of the host on a vsock connection: header and data it chose.
#![no_main]

use jk_core::vsock::{Conn, Event, HEADER_LEN, HOST_CID, State};
use libfuzzer_sys::fuzz_target;

const GUEST: u64 = 3;
const PORT: u32 = 1024;
const HOST_PORT: u32 = 0x4a4b_4354;

fuzz_target!(|data: &[u8]| {
    // Packets one after another, each after a byte: its length, and in
    // the top bit whether to address it to the connection, without which
    // almost nothing the fuzzer makes would reach past the addresses.
    let mut conn = Conn::new(GUEST, PORT, HOST_PORT, 4096);
    conn.request();
    let mut rest = data;
    while let Some((&b, tail)) = rest.split_first() {
        let n = (usize::from(b & 0x7f) + HEADER_LEN).min(tail.len());
        let mut packet = tail[..n].to_vec();
        rest = &tail[n..];
        if b & 0x80 != 0 && packet.len() >= HEADER_LEN {
            packet[0..8].copy_from_slice(&HOST_CID.to_le_bytes());
            packet[8..16].copy_from_slice(&GUEST.to_le_bytes());
            packet[16..20].copy_from_slice(&HOST_PORT.to_le_bytes());
            packet[20..24].copy_from_slice(&PORT.to_le_bytes());
        }
        match conn.receive(&packet) {
            Event::Data(start, end) => {
                assert!(start <= end && end <= packet.len());
                conn.consumed(end - start);
            }
            Event::Closed => assert_eq!(conn.state(), State::Closed),
            _ => {}
        }
        let room = conn.send_room();
        if room > 0 {
            assert!(conn.data(room).len as usize <= room);
        }
        if conn.credit_due() {
            conn.credit_update();
        }
    }
});
