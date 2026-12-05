//! The control channel: a stream from a VMM nobody checked.
#![no_main]

use jk_core::control::{FRAME_MAX, Frames, ToGuest, ToHost};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // The first byte says how the stream is cut into pieces: what comes
    // out must not depend on it.
    let Some((&cut, stream)) = data.split_first() else {
        return;
    };
    let read = |piece: usize| {
        let mut frames = Frames::new();
        let mut out = Vec::new();
        for mut chunk in stream.chunks(piece) {
            loop {
                match frames.next(&mut chunk) {
                    Ok(Some((kind, body))) => {
                        assert!(body.len() < FRAME_MAX);
                        out.push(Ok((kind, body)));
                    }
                    Ok(None) => {
                        assert!(chunk.is_empty());
                        break;
                    }
                    Err(e) => {
                        out.push(Err(e));
                        return out;
                    }
                }
            }
        }
        out
    };
    let whole = read(stream.len().max(1));
    assert_eq!(whole, read(usize::from(cut) + 1));
    for (kind, body) in whole.into_iter().flatten() {
        // A message that is understood says the same thing written again.
        if let Ok(Some(message)) = ToGuest::decode(kind, &body) {
            let again = message.encode();
            assert_eq!(ToGuest::decode(again[4], &again[5..]), Ok(Some(message)));
        }
        if let Ok(Some(message)) = ToHost::decode(kind, &body) {
            let again = message.encode();
            assert_eq!(ToHost::decode(again[4], &again[5..]), Ok(Some(message)));
        }
    }
});
