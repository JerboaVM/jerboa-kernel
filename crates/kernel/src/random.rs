//! Random numbers.
//!
//! NOT cryptographically secure yet: the generator is seeded from the clock
//! only. It becomes the kernel's CSPRNG once the entropy device (virtio-rng)
//! is driven, in the storage phase; until then `getrandom` is documented as
//! partial in the system call table.

use jk_hal::sync::SpinLock;

static STATE: SpinLock<u64> = SpinLock::new(0);

fn next(state: &mut u64) -> u64 {
    // SplitMix64.
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Fills `buf` with pseudo-random bytes.
pub fn fill(buf: &mut [u8]) {
    let mut state = STATE.lock();
    *state ^= jk_hal::time::now_ns();
    for chunk in buf.chunks_mut(8) {
        let v = next(&mut state).to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
}
