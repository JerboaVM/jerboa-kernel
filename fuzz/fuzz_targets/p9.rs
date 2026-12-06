//! Answers of a 9p server: whatever the host writes, every reader refuses
//! it or gives back something that lies inside the bytes that came.
#![no_main]

use jk_core::p9::{Error, HEADER, Reply};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&which, bytes)) = data.split_first() else {
        return;
    };
    if bytes.len() < HEADER {
        assert_eq!(Reply::of(bytes, 0, 0).err(), Some(Error::Malformed));
        return;
    }
    // Asked for with the type and tag the bytes carry, so that the
    // fields are reached.
    let (kind, tag) = (bytes[4], u16::from_le_bytes([bytes[5], bytes[6]]));
    let size = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let asked = usize::from(which) * 64;
    let reply = || Reply::of(bytes, kind, tag);
    if reply().is_err() {
        return;
    }
    assert!((HEADER..=bytes.len()).contains(&size));
    let within = |part: &[u8]| {
        let (start, end) = (bytes.as_ptr() as usize, bytes.as_ptr() as usize + size);
        let at = part.as_ptr() as usize;
        part.is_empty() || (at >= start && at + part.len() <= end)
    };
    let _ = reply().unwrap().version();
    let _ = reply().unwrap().one_qid();
    let _ = reply().unwrap().opened();
    let _ = reply().unwrap().getattr();
    let _ = reply().unwrap().statfs();
    if let Ok(qids) = reply().unwrap().walk() {
        assert!(qids.len() <= 16);
    }
    if let Ok(read) = reply().unwrap().read(asked) {
        assert!(read.len() <= asked && within(read));
    }
    if let Ok(n) = reply().unwrap().written(asked) {
        assert!(n <= asked);
    }
    if let Ok(target) = reply().unwrap().readlink() {
        assert!(within(target));
    }
    if let Ok(entries) = reply().unwrap().readdir(asked) {
        let mut total = 0;
        for e in &entries {
            assert!(!e.name.is_empty() && e.name.len() <= 255);
            assert!(!e.name.contains(&b'/') && !e.name.contains(&0));
            total += 13 + 8 + 1 + 2 + e.name.len();
        }
        assert!(total <= asked && total <= size);
    }
});
