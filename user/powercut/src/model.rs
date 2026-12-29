//! What the power-cut workload does, step by step.
//!
//! This file is compiled twice: into the program that runs in the VM and
//! into the host's checker (`xtask/src/powercut.rs`). Both derive every
//! step from its number, so the checker knows what the disk must hold
//! after any number of steps without being told.

use std::collections::BTreeMap;

/// The file the program writes a step's number to once the step is
/// durable. One block, written in place.
pub const LEDGER: &str = "ledger";
/// A file that only grows and is never synced.
pub const NOISE: &str = "noise";
pub const LEDGER_MAGIC: [u8; 8] = *b"JKLEDGER";
pub const LEDGER_LEN: usize = 4096;
pub const NOISE_SEED: u64 = 0x6e_6f69_7365;

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// The bytes of the stream `seed` from `offset` on. A file holds the
/// start of one stream, so what it must contain follows from its seed and
/// its length.
pub fn fill(seed: u64, offset: u64, buf: &mut [u8]) {
    for (i, b) in buf.iter_mut().enumerate() {
        let at = offset + i as u64;
        *b = mix(seed ^ mix(at / 8)).to_le_bytes()[(at % 8) as usize];
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(1);
        mix(self.0)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileState {
    pub seed: u64,
    pub len: u64,
}

/// One step. Each ends with the call that makes it durable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// A new file, written whole. `fsync` of the file.
    Create { name: String, seed: u64, len: u64 },
    /// More of the file's stream at its end. `fsync` of the file, or a
    /// file opened with `O_SYNC` when the new length is odd.
    Append { name: String, to: u64 },
    /// Another stream over the same length. `msync` of a shared mapping
    /// when the seed is odd; if not `fdatasync`, or `O_DSYNC` or
    /// `O_DIRECT` and nothing else, a fourth of the time each.
    Rewrite { name: String, seed: u64 },
    /// A new name. `fsync` of the directory.
    Rename { from: String, to: String },
    /// Gone. `sync`.
    Remove { name: String },
    /// Shorter. `fsync` of the file.
    Cut { name: String, to: u64 },
}

#[derive(Clone, Debug)]
pub struct Model {
    seed: u64,
    pub files: BTreeMap<String, FileState>,
    /// Bytes appended to the noise file so far.
    pub noise: u64,
}

impl Model {
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            files: BTreeMap::new(),
            noise: 0,
        }
    }

    /// Step `n` (from 1) of a model that has done the `n - 1` before it,
    /// and how many bytes the noise file grows before it.
    pub fn step(&self, n: u64) -> (Step, u64) {
        let mut rng = Rng(mix(self.seed ^ n.wrapping_mul(0x2545_f491_4f6c_dd1d)));
        let noise = if rng.below(3) == 0 {
            0
        } else {
            rng.below(9000)
        };
        let len = |rng: &mut Rng| match rng.below(8) {
            0 => 0,
            1 => 4096 * (1 + rng.below(6)),
            2 => 1 + rng.below(600),
            // Large enough for its blocks to be discarded when freed.
            3 => 70_000 + rng.below(200_000),
            _ => 1 + rng.below(48_000),
        };
        let pick = |rng: &mut Rng| {
            let at = rng.below(self.files.len() as u64) as usize;
            let (name, state) = self.files.iter().nth(at).expect("at is below the count");
            (name.clone(), *state)
        };
        let roll = rng.below(100);
        let create = self.files.is_empty() || (roll < 40 && self.files.len() < 24);
        let step = if create {
            Step::Create {
                name: format!("f{n}"),
                seed: rng.next(),
                len: len(&mut rng),
            }
        } else {
            let (name, state) = pick(&mut rng);
            match roll {
                // Half of them short, as a log grows: a record at a
                // time, most of them inside the block the file ends in.
                0..55 => Step::Append {
                    name,
                    to: state.len
                        + if rng.below(2) == 0 {
                            1 + rng.below(400)
                        } else {
                            len(&mut rng)
                        },
                },
                55..68 => Step::Rewrite {
                    name,
                    seed: rng.next(),
                },
                68..80 => Step::Rename {
                    from: name,
                    to: format!("r{n}"),
                },
                80..90 => Step::Cut {
                    name,
                    to: rng.below(state.len + 1),
                },
                _ => Step::Remove { name },
            }
        };
        (step, noise)
    }

    pub fn apply(&mut self, step: &Step, noise: u64) {
        self.noise += noise;
        match step {
            Step::Create { name, seed, len } => {
                self.files.insert(
                    name.clone(),
                    FileState {
                        seed: *seed,
                        len: *len,
                    },
                );
            }
            Step::Append { name, to } | Step::Cut { name, to } => {
                self.files.get_mut(name).expect("the step's file").len = *to;
            }
            Step::Rewrite { name, seed } => {
                self.files.get_mut(name).expect("the step's file").seed = *seed;
            }
            Step::Rename { from, to } => {
                let state = self.files.remove(from).expect("the step's file");
                self.files.insert(to.clone(), state);
            }
            Step::Remove { name } => {
                self.files.remove(name);
            }
        }
    }
}
