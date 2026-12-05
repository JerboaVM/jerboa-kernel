//! The bytes of the network, kept in pages.
//!
//! What a device receives stays in the page the device wrote; what an
//! application sends is copied once, into pages the device then reads.
//! A [`Chunk`] is a run of bytes in one page and [`Bytes`] a queue of
//! them: a socket's data waiting to be read or to be acknowledged.

use alloc::collections::VecDeque;

use jk_core::net::tcp::Payload;
use jk_core::net::wire::Sum;
use jk_hal::addr::{PAGE_SIZE, PhysAddr};
use jk_hal::frame;

use crate::mm::frames::Frame;

/// A piece this small is copied next to the one before it instead of
/// keeping its own page: a thousand one-byte segments must not hold a
/// thousand pages.
const COMPACT: usize = 1024;

/// Bytes `off..off + len` of a page.
#[derive(Clone)]
pub struct Chunk {
    frame: Frame,
    off: u32,
    len: u32,
}

impl Chunk {
    pub fn new(frame: Frame, off: usize, len: usize) -> Chunk {
        assert!(off <= PAGE_SIZE && len <= PAGE_SIZE - off);
        Chunk {
            frame,
            off: off as u32,
            len: len as u32,
        }
    }

    /// A new page holding `data`, which fits in one.
    pub fn copy_of(data: &[u8]) -> Option<Chunk> {
        let frame = Frame::alloc()?;
        frame::write(frame.addr(), 0, data);
        Some(Chunk::new(frame, 0, data.len()))
    }

    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn page(&self) -> PhysAddr {
        self.frame.addr()
    }

    pub fn offset(&self) -> usize {
        self.off as usize
    }

    /// Where the bytes are, for a device.
    pub fn addr(&self) -> u64 {
        self.frame.addr().0 + u64::from(self.off)
    }

    pub fn read(&self, at: usize, buf: &mut [u8]) {
        assert!(at + buf.len() <= self.len());
        frame::read(self.frame.addr(), self.offset() + at, buf);
    }

    pub fn advance(&mut self, n: usize) {
        assert!(n <= self.len());
        self.off += n as u32;
        self.len -= n as u32;
    }

    pub fn truncate(&mut self, n: usize) {
        self.len = self.len.min(n as u32);
    }

    /// Splits off the first `n` bytes.
    pub fn split(&mut self, n: usize) -> Chunk {
        let mut head = self.clone();
        head.truncate(n);
        self.advance(n);
        head
    }

    /// Adds these bytes to a checksum. `odd` says whether an odd number
    /// of bytes came before them and is updated.
    pub fn sum(&self, mut sum: Sum, odd: &mut bool) -> Sum {
        let mut buf = [0u8; 512];
        let mut at = 0;
        while at < self.len() {
            let n = (self.len() - at).min(buf.len());
            self.read(at, &mut buf[..n]);
            let mut piece = &buf[..n];
            if *odd {
                // The byte pairs with the last one of the piece before.
                sum = sum.add16(u16::from(piece[0]));
                piece = &piece[1..];
                *odd = false;
            }
            sum = sum.add(piece);
            *odd = piece.len() % 2 == 1;
            at += n;
        }
        sum
    }
}

/// A queue of bytes.
#[derive(Default, Clone)]
pub struct Bytes {
    chunks: VecDeque<Chunk>,
    len: usize,
}

impl Bytes {
    pub const fn new() -> Bytes {
        Bytes {
            chunks: VecDeque::new(),
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn chunks(&self) -> impl Iterator<Item = &Chunk> {
        self.chunks.iter()
    }

    /// Adds `chunk` at the end. Bytes that follow the last ones in the
    /// same page extend it; a small piece is copied into the room the
    /// last page has left, when nobody else holds that page.
    pub fn push(&mut self, chunk: Chunk) {
        if chunk.is_empty() {
            return;
        }
        self.len += chunk.len();
        if let Some(last) = self.chunks.back_mut() {
            let end = last.offset() + last.len();
            if last.page() == chunk.page() && end == chunk.offset() {
                last.len += chunk.len;
                return;
            }
            if chunk.len() <= COMPACT && end + chunk.len() <= PAGE_SIZE && last.frame.refs() == 1 {
                frame::write_from_phys(last.page(), end, PhysAddr(chunk.addr()), chunk.len());
                last.len += chunk.len;
                return;
            }
        }
        self.chunks.push_back(chunk);
    }

    /// Adds `chunk` at the end as it is: it stays in its own page, which
    /// others may hold too.
    pub fn push_shared(&mut self, chunk: Chunk) {
        if chunk.is_empty() {
            return;
        }
        self.len += chunk.len();
        if let Some(last) = self.chunks.back_mut()
            && last.page() == chunk.page()
            && last.offset() + last.len() == chunk.offset()
        {
            last.len += chunk.len;
            return;
        }
        self.chunks.push_back(chunk);
    }

    pub fn append_shared(&mut self, mut other: Bytes) {
        while let Some(chunk) = other.chunks.pop_front() {
            self.push_shared(chunk);
        }
    }

    pub fn append(&mut self, mut other: Bytes) {
        while let Some(chunk) = other.chunks.pop_front() {
            self.push(chunk);
        }
    }

    pub fn push_front(&mut self, chunk: Chunk) {
        if !chunk.is_empty() {
            self.len += chunk.len();
            self.chunks.push_front(chunk);
        }
    }

    /// Takes up to `max` bytes off the front, in one piece.
    pub fn pop(&mut self, max: usize) -> Option<Chunk> {
        let first = self.chunks.front_mut()?;
        let chunk = if first.len() > max {
            first.split(max)
        } else {
            self.chunks.pop_front()?
        };
        self.len -= chunk.len();
        Some(chunk)
    }

    /// Drops the first `n` bytes.
    pub fn advance(&mut self, mut n: usize) {
        assert!(n <= self.len);
        self.len -= n;
        while n > 0 {
            let first = self.chunks.front_mut().expect("the length counts chunks");
            if first.len() > n {
                first.advance(n);
                return;
            }
            n -= first.len();
            self.chunks.pop_front();
        }
    }

    pub fn truncate(&mut self, n: usize) {
        while self.len > n {
            let last = self.chunks.back_mut().expect("the length counts chunks");
            let over = self.len - n;
            if last.len() > over {
                last.len -= over as u32;
                self.len = n;
                return;
            }
            self.len -= last.len();
            self.chunks.pop_back();
        }
    }

    /// The last page and where its free room starts, if it has room and
    /// can be written on: for whoever appends to fill it first.
    pub fn tail_room(&self) -> Option<(Frame, usize)> {
        let last = self.chunks.back()?;
        let end = last.offset() + last.len();
        (end < PAGE_SIZE && last.frame.refs() == 1).then(|| (last.frame.clone(), end))
    }

    /// New references to bytes `offset..offset + len`, given to `each`
    /// piece by piece.
    pub fn share(&self, mut offset: usize, mut len: usize, mut each: impl FnMut(Chunk)) {
        assert!(offset + len <= self.len);
        for chunk in &self.chunks {
            if len == 0 {
                break;
            }
            if offset >= chunk.len() {
                offset -= chunk.len();
                continue;
            }
            let mut piece = chunk.clone();
            piece.advance(offset);
            piece.truncate(len);
            offset = 0;
            len -= piece.len();
            each(piece);
        }
    }

    /// Copies the first bytes into `buf`; returns how many there were.
    pub fn peek(&self, buf: &mut [u8]) -> usize {
        let mut at = 0;
        for chunk in &self.chunks {
            if at == buf.len() {
                break;
            }
            let n = chunk.len().min(buf.len() - at);
            chunk.read(0, &mut buf[at..at + n]);
            at += n;
        }
        at
    }

    pub fn sum(&self, mut sum: Sum) -> Sum {
        let mut odd = false;
        for chunk in &self.chunks {
            sum = chunk.sum(sum, &mut odd);
        }
        sum
    }
}

impl Payload for Bytes {
    fn len(&self) -> usize {
        self.len
    }

    fn advance(&mut self, n: usize) {
        Bytes::advance(self, n);
    }

    fn truncate(&mut self, n: usize) {
        Bytes::truncate(self, n);
    }
}
