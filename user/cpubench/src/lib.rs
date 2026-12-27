//! The kernels of `cpubench`, one kind of work each. They are the same
//! source for every way of running it: natively, translated from ARM64 by
//! the wasm kernel, and compiled straight to WebAssembly (`run`).

use std::hint::black_box;

/// Name, iterations of one round, and the work.
type Kernel = (&'static str, u64, fn(u64) -> u64);

pub const KERNELS: [Kernel; 9] = [
    ("integer loop", 40_000_000, integer),
    ("calls (fib)", 32, fib_round),
    ("sha256", 40_000, sha256),
    ("sieve", 4_000_000, sieve),
    ("pointer chase, 32 MiB", 2_000_000, chase),
    ("matrix product, f64", 160, matrix),
    ("sort", 400_000, sort),
    ("bytecode interpreter", 20_000_000, interpreter),
    ("memcpy, 1 MiB", 2_000, copies),
];

fn integer(n: u64) -> u64 {
    let (mut a, mut b) = (0x9e37_79b9_7f4a_7c15u64, 1u64);
    for i in 0..n {
        a ^= a << 13;
        a ^= a >> 7;
        a ^= a << 17;
        b = b
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(a ^ i);
    }
    a ^ b
}

#[inline(never)]
fn fib(n: u64) -> u64 {
    if black_box(n) < 2 {
        n
    } else {
        fib(n - 1) + fib(n - 2)
    }
}

fn fib_round(n: u64) -> u64 {
    fib(n)
}

fn sha256(n: u64) -> u64 {
    // The round constants, computed: the fractional cube roots of primes.
    let mut k = [0u32; 64];
    let (mut p, mut at) = (2u64, 0);
    while at < 64 {
        if (2..p).all(|d| p % d != 0) {
            let c = (p as f64).cbrt();
            k[at] = ((c - c.floor()) * 4_294_967_296.0) as u32;
            at += 1;
        }
        p += 1;
    }
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    for block in 0..n {
        let mut w = [0u32; 64];
        for (i, w) in w.iter_mut().take(16).enumerate() {
            *w = (block as u32).wrapping_mul(i as u32 + 1);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut s = h;
        for i in 0..64 {
            let e = s[4];
            let t1 = s[7]
                .wrapping_add(e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25))
                .wrapping_add((e & s[5]) ^ (!e & s[6]))
                .wrapping_add(k[i])
                .wrapping_add(w[i]);
            let a = s[0];
            let t2 = (a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22))
                .wrapping_add((a & s[1]) ^ (a & s[2]) ^ (s[1] & s[2]));
            s = [
                t1.wrapping_add(t2),
                s[0],
                s[1],
                s[2],
                s[3].wrapping_add(t1),
                s[4],
                s[5],
                s[6],
            ];
        }
        for (h, s) in h.iter_mut().zip(s) {
            *h = h.wrapping_add(s);
        }
    }
    u64::from(h[0]) << 32 | u64::from(h[7])
}

fn sieve(n: u64) -> u64 {
    let n = n as usize;
    let mut composite = vec![false; n + 1];
    let mut i = 2;
    while i * i <= n {
        if !composite[i] {
            let mut j = i * i;
            while j <= n {
                composite[j] = true;
                j += i;
            }
        }
        i += 1;
    }
    composite[2..].iter().filter(|c| !**c).count() as u64
}

fn random(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn chase(n: u64) -> u64 {
    const LEN: usize = 32 << 20 >> 3;
    let mut next: Vec<u64> = (0..LEN as u64).collect();
    let mut seed = 88_172_645_463_325_252;
    // One cycle through every element (Sattolo).
    for i in (1..LEN).rev() {
        let j = (random(&mut seed) % i as u64) as usize;
        next.swap(i, j);
    }
    let mut at = 0u64;
    for _ in 0..n {
        at = next[at as usize];
    }
    at
}

fn matrix(n: u64) -> u64 {
    let n = n as usize;
    let a: Vec<f64> = (0..n * n).map(|i| i as f64 * 0.5).collect();
    let b: Vec<f64> = (0..n * n).map(|i| (i % 97) as f64).collect();
    let mut c = vec![0f64; n * n];
    for _ in 0..8 {
        for i in 0..n {
            for k in 0..n {
                let x = a[i * n + k];
                for (c, b) in c[i * n..][..n].iter_mut().zip(&b[k * n..][..n]) {
                    *c += x * b;
                }
            }
        }
    }
    c.iter().sum::<f64>().to_bits()
}

fn sort(n: u64) -> u64 {
    let mut seed = 0x1234_5678_9abc_def1;
    let mut v: Vec<u64> = (0..n).map(|_| random(&mut seed)).collect();
    v.sort_unstable();
    v[n as usize / 2]
}

fn interpreter(n: u64) -> u64 {
    // A register machine: a loop of eight operations.
    let code = black_box([0u8, 1, 2, 3, 0, 4, 5, 6]);
    let (mut a, mut b, mut left, mut pc) = (1u64, 3u64, n, 0usize);
    while left > 0 {
        left -= 1;
        match code[pc] {
            0 => a = a.wrapping_add(b),
            1 => b ^= a >> 3,
            2 => a = a.rotate_left(5),
            3 => b = b.wrapping_mul(31),
            4 => a = a.wrapping_sub(b),
            5 => b = b.wrapping_add(1),
            6 => {
                pc = 0;
                continue;
            }
            _ => unreachable!(),
        }
        pc += 1;
    }
    a ^ b
}

fn copies(n: u64) -> u64 {
    let from = vec![7u8; 1 << 20];
    let mut to = vec![0u8; 1 << 20];
    for i in 0..n {
        to.copy_from_slice(black_box(&from));
        black_box(&mut to)[i as usize & 0xfffff] = 1;
    }
    to.iter().map(|b| u64::from(*b)).sum()
}

/// For a host that calls the kernels itself.
#[unsafe(no_mangle)]
pub extern "C" fn run(kernel: u32) -> u64 {
    let (_, n, f) = KERNELS[kernel as usize];
    f(black_box(n))
}
