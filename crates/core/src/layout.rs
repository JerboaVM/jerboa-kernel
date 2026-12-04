//! Where the movable parts of a program's address space go.
//!
//! Each boot places the program image (when it is position independent),
//! the heap, the area `mmap` allocates from and the stack at addresses an
//! attacker cannot guess: a corrupted pointer is then far more likely to
//! fault than to hit something useful. The amounts are Linux's defaults
//! for a 47-bit address space, so that programs see addresses of the
//! shape they see there.

const PAGE: usize = 4096;

/// Base of a position-independent image before randomization.
pub const PIE_BASE: usize = 0x5555_5555_0000;
/// Top of the `mmap` area before randomization.
pub const MAP_TOP: usize = 0x7f00_0000_0000;

/// Random pages subtracted from the top of the `mmap` area and added to
/// the image base: 2^28 pages, 1 TiB.
const MAP_BITS: u32 = 28;
/// Random pages subtracted from the stack top: 2^22 pages, 16 GiB.
const STACK_BITS: u32 = 22;
/// Random pages between the image and the heap: 2^13 pages, 32 MiB.
const BRK_BITS: u32 = 13;

/// The addresses chosen for one address space.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Layout {
    /// Where a position-independent image is loaded.
    pub pie_base: usize,
    /// Bytes left free between the end of the image and the heap.
    pub brk_gap: usize,
    /// Automatic placement of mappings starts below this address.
    pub map_top: usize,
    /// End of the stack mapping, page aligned.
    pub stack_top: usize,
    /// Bytes left unused at the very top of the stack, a multiple of 16:
    /// moves the stack contents within their page.
    pub stack_skew: usize,
}

impl Layout {
    /// The same addresses at every boot, for debugging (`aslr=off`).
    pub const fn fixed(user_end: usize) -> Self {
        Self {
            pie_base: PIE_BASE,
            brk_gap: 0,
            map_top: MAP_TOP,
            stack_top: user_end,
            stack_skew: 0,
        }
    }

    /// Addresses drawn from 128 random bits. `user_end` is the first
    /// address a program cannot use, page aligned.
    pub fn randomized(user_end: usize, random: [u64; 2]) -> Self {
        let mut bits = (random[0] as u128) | ((random[1] as u128) << 64);
        let mut take = |n: u32| {
            let value = (bits & ((1 << n) - 1)) as usize;
            bits >>= n;
            value
        };
        Self {
            pie_base: PIE_BASE + take(MAP_BITS) * PAGE,
            brk_gap: take(BRK_BITS) * PAGE,
            map_top: MAP_TOP - take(MAP_BITS) * PAGE,
            stack_top: user_end - take(STACK_BITS) * PAGE,
            stack_skew: take(8) * 16,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER_END: usize = 0x7fff_ffff_f000;
    const STACK_SIZE: usize = 8 << 20;
    /// More than any image the kernel loads.
    const IMAGE_ROOM: usize = 1 << 36;

    fn valid(l: &Layout) {
        for addr in [l.pie_base, l.brk_gap, l.map_top, l.stack_top] {
            assert_eq!(addr % PAGE, 0, "{l:x?}");
        }
        assert_eq!(l.stack_skew % 16, 0);
        assert!(l.stack_skew < PAGE);
        // Image and heap, then the mmap area, then the stack, with room
        // between them and nothing above the user range.
        assert!(
            l.pie_base + IMAGE_ROOM + l.brk_gap < l.map_top - (1 << 40),
            "{l:x?}"
        );
        assert!(l.map_top <= l.stack_top - STACK_SIZE, "{l:x?}");
        assert!(l.stack_top <= USER_END);
    }

    #[test]
    fn every_extreme_gives_a_valid_layout() {
        valid(&Layout::fixed(USER_END));
        for r in [
            [0, 0],
            [u64::MAX, u64::MAX],
            [u64::MAX, 0],
            [0, u64::MAX],
            [0x5555_5555_5555_5555, 0xaaaa_aaaa_aaaa_aaaa],
        ] {
            valid(&Layout::randomized(USER_END, r));
        }
        assert_eq!(
            Layout::randomized(USER_END, [0, 0]),
            Layout::fixed(USER_END)
        );
    }

    #[test]
    fn random_bits_move_every_part() {
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let first = Layout::randomized(USER_END, [next(), next()]);
        let mut moved = [false; 5];
        for _ in 0..1000 {
            let l = Layout::randomized(USER_END, [next(), next()]);
            valid(&l);
            moved[0] |= l.pie_base != first.pie_base;
            moved[1] |= l.brk_gap != first.brk_gap;
            moved[2] |= l.map_top != first.map_top;
            moved[3] |= l.stack_top != first.stack_top;
            moved[4] |= l.stack_skew != first.stack_skew;
        }
        assert_eq!(moved, [true; 5]);
    }

    #[test]
    fn each_part_uses_bits_of_its_own() {
        // Changing the bits of one part leaves the others where they were.
        let base = Layout::randomized(USER_END, [0, 0]);
        let pie_only = Layout::randomized(USER_END, [(1 << MAP_BITS) - 1, 0]);
        assert_ne!(pie_only.pie_base, base.pie_base);
        assert_eq!(
            (
                pie_only.brk_gap,
                pie_only.map_top,
                pie_only.stack_top,
                pie_only.stack_skew
            ),
            (0, MAP_TOP, USER_END, 0)
        );
    }
}
