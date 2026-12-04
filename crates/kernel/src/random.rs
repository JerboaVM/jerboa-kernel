//! Random numbers: the kernel's generator and where its entropy comes from.
//!
//! The generator is ChaCha20 with fast key erasure (`jk_core::chacha`). At
//! boot it is seeded from what the machine offers: the seed the VMM puts
//! in the device tree (ARM64), the processor's generator (RDSEED, RDRAND,
//! RNDR), and the entropy device once it is driven. The time is mixed in
//! too but counts for nothing.
//!
//! Each CPU draws from a generator of its own, forked from the main one,
//! so that `getrandom` on one CPU never waits for another. When new
//! entropy arrives the CPUs fork again at their next request.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use jk_core::chacha::Rng;
use jk_hal::boot::BootInfo;
use jk_hal::cpu::{self, MAX_CPUS};
use jk_hal::sync::SpinLock;

static MAIN: SpinLock<Rng> = SpinLock::new(Rng::new());
/// Counts the times entropy was added: a CPU's generator forked at an
/// older count is stale.
static GENERATION: AtomicU64 = AtomicU64::new(1);
static SEEDED: AtomicBool = AtomicBool::new(false);

struct PerCpu {
    rng: Rng,
    generation: u64,
}

static CPUS: [SpinLock<PerCpu>; MAX_CPUS] = [const {
    SpinLock::new(PerCpu {
        rng: Rng::new(),
        generation: 0,
    })
}; MAX_CPUS];

/// Mixes entropy into the generator. `bits` is how much of it the caller
/// vouches for.
pub fn add_entropy(data: &[u8], bits: u32) {
    let mut main = MAIN.lock();
    main.mix(data, bits);
    SEEDED.store(main.seeded(), Ordering::Release);
    GENERATION.fetch_add(1, Ordering::AcqRel);
}

/// Seeds the generator from what the machine offers at boot.
pub fn init(boot: &BootInfo) {
    let seed = boot.seed.as_slice();
    if !seed.is_empty() {
        add_entropy(seed, seed.len() as u32 * 8);
    }
    let mut words = [0u8; 64];
    let mut got = 0;
    for chunk in words.chunks_mut(8) {
        let Some(value) = cpu::hardware_random() else {
            break;
        };
        chunk.copy_from_slice(&value.to_le_bytes());
        got += 8;
    }
    if got > 0 {
        add_entropy(&words[..got], got as u32 * 8);
    }
    // Helps against two VMs with the same seed; proves nothing.
    add_entropy(&jk_hal::time::now_ns().to_le_bytes(), 0);
    if !seeded() {
        crate::klog!(
            "random: the machine gave no entropy (no seed from the VMM, no generator in the CPU): random numbers are predictable until the entropy device is read"
        );
    }
}

/// Whether the generator has been given enough entropy to be trusted.
pub fn seeded() -> bool {
    SEEDED.load(Ordering::Acquire)
}

/// Fills `buf` with random bytes.
pub fn fill(buf: &mut [u8]) {
    let mut local = CPUS[cpu::id()].lock();
    let generation = GENERATION.load(Ordering::Acquire);
    if local.generation != generation {
        local.rng = MAIN.lock().fork();
        local.generation = generation;
    }
    local.rng.fill(buf);
}
