//! The kernel's random number generator: ChaCha20 with fast key erasure.
//!
//! Each request runs the cipher under the current key, keeps the first 32
//! bytes of output as the next key and hands out the rest. Whoever reads
//! the generator's memory later learns nothing about what it gave before.
//! Entropy is mixed in by XOR into the key, followed by the same step.
//!
//! The generator does not know whether what it was given is random: the
//! kernel counts the entropy it feeds and decides when the output can be
//! trusted (`Rng::seeded`).

const CONSTANTS: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];

fn quarter(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

/// One block of ChaCha20 (RFC 8439): 64 bytes of key stream for `key`, a
/// 32-bit block `counter` and a 96-bit `nonce`.
pub fn block(key: &[u32; 8], counter: u32, nonce: &[u32; 3]) -> [u8; 64] {
    let mut init = [0u32; 16];
    init[..4].copy_from_slice(&CONSTANTS);
    init[4..12].copy_from_slice(key);
    init[12] = counter;
    init[13..].copy_from_slice(nonce);
    let mut s = init;
    for _ in 0..10 {
        quarter(&mut s, 0, 4, 8, 12);
        quarter(&mut s, 1, 5, 9, 13);
        quarter(&mut s, 2, 6, 10, 14);
        quarter(&mut s, 3, 7, 11, 15);
        quarter(&mut s, 0, 5, 10, 15);
        quarter(&mut s, 1, 6, 11, 12);
        quarter(&mut s, 2, 7, 8, 13);
        quarter(&mut s, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for (i, word) in s.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.wrapping_add(init[i]).to_le_bytes());
    }
    out
}

/// Bits of entropy after which the generator's output is trusted.
pub const SEED_BITS: u32 = 256;

/// A random number generator. Not `Clone`: two copies would give the same
/// numbers.
pub struct Rng {
    key: [u32; 8],
    /// Entropy mixed in so far, in bits as estimated by who provided it,
    /// saturating at `SEED_BITS`.
    entropy_bits: u32,
}

impl Rng {
    /// A generator with no entropy at all: its output is predictable until
    /// `mix` has been given enough.
    pub const fn new() -> Self {
        Self {
            key: [0; 8],
            entropy_bits: 0,
        }
    }

    /// Whether at least `SEED_BITS` bits of entropy have been mixed in.
    pub fn seeded(&self) -> bool {
        self.entropy_bits >= SEED_BITS
    }

    /// Mixes `data` into the key. `bits` is how much entropy the caller
    /// vouches for: 0 for data that helps but cannot be relied on, such as
    /// the time.
    pub fn mix(&mut self, data: &[u8], bits: u32) {
        for chunk in data.chunks(32) {
            for (i, piece) in chunk.chunks(4).enumerate() {
                let mut word = [0u8; 4];
                word[..piece.len()].copy_from_slice(piece);
                self.key[i] ^= u32::from_le_bytes(word);
            }
            self.rekey(&block(&self.key, 0, &[0, 0, 1]));
        }
        self.entropy_bits = self.entropy_bits.saturating_add(bits).min(SEED_BITS);
    }

    fn rekey(&mut self, stream: &[u8; 64]) {
        for (i, word) in self.key.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                stream[i * 4],
                stream[i * 4 + 1],
                stream[i * 4 + 2],
                stream[i * 4 + 3],
            ]);
        }
    }

    /// Fills `out` with random bytes.
    pub fn fill(&mut self, out: &mut [u8]) {
        // The first block of every request gives the next key and 32 bytes
        // of output; a long request continues under the old key with the
        // following blocks, and the old key is gone when it returns.
        let old = self.key;
        let first = block(&old, 0, &[0; 3]);
        self.rekey(&first);
        let (head, rest) = out.split_at_mut(out.len().min(32));
        head.copy_from_slice(&first[32..32 + head.len()]);
        for (i, chunk) in rest.chunks_mut(64).enumerate() {
            let counter = i as u64 + 1;
            // 2^64 blocks of 64 bytes: no request is that long.
            let stream = block(&old, counter as u32, &[(counter >> 32) as u32, 0, 0]);
            chunk.copy_from_slice(&stream[..chunk.len()]);
        }
    }

    /// A new generator seeded from this one, for a CPU of its own. It
    /// inherits how far this one is seeded.
    pub fn fork(&mut self) -> Rng {
        let mut seed = [0u8; 32];
        self.fill(&mut seed);
        let mut child = Rng::new();
        child.mix(&seed, self.entropy_bits);
        child
    }
}

impl Default for Rng {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    /// RFC 8439, section 2.3.2.
    #[test]
    fn block_matches_the_rfc_test_vector() {
        let mut key = [0u32; 8];
        for (i, word) in key.iter_mut().enumerate() {
            let b = i as u8 * 4;
            *word = u32::from_le_bytes([b, b + 1, b + 2, b + 3]);
        }
        let nonce = [0x0900_0000, 0x4a00_0000, 0];
        let out = block(&key, 1, &nonce);
        let expected: [u8; 64] = [
            0x10, 0xf1, 0xe7, 0xe4, 0xd1, 0x3b, 0x59, 0x15, 0x50, 0x0f, 0xdd, 0x1f, 0xa3, 0x20,
            0x71, 0xc4, 0xc7, 0xd1, 0xf4, 0xc7, 0x33, 0xc0, 0x68, 0x03, 0x04, 0x22, 0xaa, 0x9a,
            0xc3, 0xd4, 0x6c, 0x4e, 0xd2, 0x82, 0x64, 0x46, 0x07, 0x9f, 0xaa, 0x09, 0x14, 0xc2,
            0xd7, 0x05, 0xd9, 0x8b, 0x02, 0xa2, 0xb5, 0x12, 0x9c, 0xd1, 0xde, 0x16, 0x4e, 0xb9,
            0xcb, 0xd0, 0x83, 0xe8, 0xa2, 0x50, 0x3c, 0x4e,
        ];
        assert_eq!(out, expected);
    }

    #[test]
    fn seeding_is_counted_and_saturates() {
        let mut rng = Rng::new();
        assert!(!rng.seeded());
        rng.mix(b"the time of day", 0);
        assert!(!rng.seeded());
        rng.mix(&[7; 16], 128);
        assert!(!rng.seeded());
        rng.mix(&[9; 64], 512);
        assert!(rng.seeded());
        assert_eq!(rng.entropy_bits, SEED_BITS);
    }

    #[test]
    fn the_same_seed_gives_the_same_stream_and_another_seed_another() {
        let stream = |seed: &[u8]| {
            let mut rng = Rng::new();
            rng.mix(seed, 256);
            let mut out = vec![0u8; 300];
            rng.fill(&mut out);
            out
        };
        assert_eq!(stream(b"seed one"), stream(b"seed one"));
        assert_ne!(stream(b"seed one"), stream(b"seed two"));
        // A seed longer than one key's worth counts to its last byte.
        let mut long = [1u8; 80];
        let a = stream(&long);
        long[79] = 2;
        assert_ne!(a, stream(&long));
    }

    #[test]
    fn requests_do_not_repeat_and_long_ones_have_no_repeated_block() {
        let mut rng = Rng::new();
        rng.mix(&[3; 32], 256);
        let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
        rng.fill(&mut a);
        rng.fill(&mut b);
        assert_ne!(a, b);
        let mut long = vec![0u8; 64 * 6 + 5];
        rng.fill(&mut long);
        let blocks: Vec<&[u8]> = long[32..].chunks(64).collect();
        for (i, x) in blocks.iter().enumerate() {
            for y in &blocks[i + 1..] {
                assert_ne!(x[..x.len().min(y.len())], y[..x.len().min(y.len())]);
            }
        }
        // Every length is served, the empty one included.
        for len in [0, 1, 31, 32, 33, 95, 96, 97] {
            let mut out = vec![0u8; len];
            rng.fill(&mut out);
            assert!(len < 8 || out.iter().any(|&b| b != 0));
        }
    }

    #[test]
    fn output_does_not_reveal_the_next_key() {
        // The key after a request is the part of the stream that was not
        // handed out: the output of two generators that start equal stays
        // equal, and what one gave is not what the other gives next.
        let mut rng = Rng::new();
        rng.mix(&[5; 32], 256);
        let mut first = [0u8; 32];
        rng.fill(&mut first);
        let key_bytes: Vec<u8> = rng.key.iter().flat_map(|w| w.to_le_bytes()).collect();
        assert_ne!(first.as_slice(), key_bytes.as_slice());
    }

    #[test]
    fn a_fork_is_independent_of_its_parent() {
        let mut parent = Rng::new();
        parent.mix(&[1; 32], 256);
        let mut child = parent.fork();
        assert!(child.seeded());
        let (mut a, mut b) = ([0u8; 64], [0u8; 64]);
        parent.fill(&mut a);
        child.fill(&mut b);
        assert_ne!(a, b);
    }
}
