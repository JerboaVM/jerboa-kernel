//! How much of a file to read from disk when a read finds a page missing.
//!
//! A file read in order is read ahead in a window that doubles while the
//! reads go on from where the last one ended; a read anywhere else brings
//! what it asked for and no more. A fixed window made every random read
//! of 4 KiB bring 128 KiB from the disk.

/// The read-ahead of one file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Window {
    /// The page after the last read from disk.
    next: u32,
    /// The pages read ahead last time; 0 after a jump.
    size: u32,
}

impl Window {
    /// Pages to read from `index` when a read of `want` pages finds it
    /// missing, within `min..=max` while the file is read in order.
    pub fn advance(&mut self, index: u32, want: u32, min: u32, max: u32) -> u32 {
        let in_order = index == 0 || index == self.next;
        self.size = if in_order {
            self.size.saturating_mul(2).clamp(min, max)
        } else {
            0
        };
        let count = want.max(self.size).clamp(1, max.max(1));
        self.next = index.saturating_add(count);
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_in_order_grows_the_window() {
        let mut w = Window::default();
        let mut at = 0;
        let mut sizes = alloc::vec::Vec::new();
        for _ in 0..5 {
            let n = w.advance(at, 1, 32, 256);
            sizes.push(n);
            at += n;
        }
        assert_eq!(sizes, [32, 64, 128, 256, 256]);
    }

    #[test]
    fn a_jump_reads_what_was_asked() {
        let mut w = Window::default();
        assert_eq!(w.advance(0, 1, 32, 256), 32);
        assert_eq!(
            w.advance(5000, 1, 32, 256),
            1,
            "random 4 KiB reads bring 4 KiB"
        );
        assert_eq!(w.advance(77, 4, 32, 256), 4);
        // Going on from the jump is in order again.
        assert_eq!(w.advance(81, 1, 32, 256), 32);
        assert_eq!(w.advance(113, 1, 32, 256), 64);
    }

    #[test]
    fn a_large_read_gets_what_it_asks_within_the_maximum() {
        let mut w = Window::default();
        assert_eq!(w.advance(9, 100, 32, 256), 100);
        assert_eq!(w.advance(500, 1000, 32, 256), 256);
        assert_eq!(w.advance(u32::MAX, 1, 32, 256), 1, "no overflow at the end");
    }
}
