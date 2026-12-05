//! The driver's side of a virtqueue against a device that writes what it
//! likes to the memory they share.
//!
//! The input is a script: the driver adds requests, asks whether to
//! notify, takes completions and arms the interrupt, and between those
//! the device writes bytes anywhere in the queue. Whatever it writes, the
//! driver returns `Broken` or a request it did hand out, never the same
//! one twice, and its count of free entries stays within the queue.
#![no_main]

use std::cell::RefCell;

use jk_core::virtq::{AddError, Layout, Mem, Queue, Seg};
use libfuzzer_sys::fuzz_target;

struct Shared(RefCell<Vec<u8>>);

impl Mem for &Shared {
    fn read_u16(&self, off: usize) -> u16 {
        let m = self.0.borrow();
        u16::from_le_bytes([m[off], m[off + 1]])
    }
    fn read_u32(&self, off: usize) -> u32 {
        let m = self.0.borrow();
        u32::from_le_bytes([m[off], m[off + 1], m[off + 2], m[off + 3]])
    }
    fn write_u16(&self, off: usize, value: u16) {
        self.0.borrow_mut()[off..off + 2].copy_from_slice(&value.to_le_bytes());
    }
    fn write_u32(&self, off: usize, value: u32) {
        self.0.borrow_mut()[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }
    fn write_u64(&self, off: usize, value: u64) {
        self.0.borrow_mut()[off..off + 8].copy_from_slice(&value.to_le_bytes());
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&shape, mut script)) = data.split_first() else {
        return;
    };
    let size = 1u16 << (1 + shape % 5);
    let layout = Layout::new(size);
    let shared = Shared(RefCell::new(vec![0; layout.bytes]));
    let mut queue = Queue::new(&shared, size, shape & 0x80 != 0);
    // The chains the driver handed out and has not got back, by head.
    let mut out = vec![0u16; size as usize];
    let mut in_flight = 0u16;
    while let Some((&op, rest)) = script.split_first() {
        script = rest;
        match op % 5 {
            0 => {
                let count = 1 + (op as usize >> 3) % 4;
                let seg = |write| Seg {
                    addr: 0x1000,
                    len: 512,
                    write,
                };
                let mut segs = vec![seg(false); count];
                if count > 1 {
                    segs[count - 1] = seg(true);
                }
                match queue.add(&segs) {
                    Ok(head) => {
                        assert!(head < size && out[head as usize] == 0);
                        out[head as usize] = count as u16;
                        in_flight += count as u16;
                    }
                    Err(AddError::Full) => assert!(queue.free() < count as u16),
                    // More buffers than the queue has entries.
                    Err(AddError::Invalid) => assert!(count > size as usize),
                }
            }
            1 => {
                core::hint::black_box(queue.needs_notify());
            }
            2 => match queue.pop() {
                Ok(Some((head, _))) => {
                    let count = core::mem::take(&mut out[head as usize]);
                    assert!(count != 0, "a request came back that was not out");
                    in_flight -= count;
                }
                Ok(None) => {}
                // A broken queue is never used again.
                Err(_) => return,
            },
            3 => {
                core::hint::black_box(queue.arm());
            }
            _ => {
                // The device: a few bytes anywhere in the queue.
                let Some((at, rest)) = script.split_first_chunk::<2>() else {
                    return;
                };
                let len = (op as usize >> 3).min(rest.len());
                let at = u16::from_le_bytes(*at) as usize % layout.bytes;
                let end = (at + len).min(layout.bytes);
                shared.0.borrow_mut()[at..end].copy_from_slice(&rest[..end - at]);
                script = &rest[len..];
            }
        }
        assert_eq!(queue.free(), size - in_flight);
        assert_eq!(queue.in_flight(), in_flight != 0);
    }
});
