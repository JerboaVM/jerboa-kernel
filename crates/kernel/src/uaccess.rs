//! Reading and writing the application's memory from system calls.
//!
//! Everything here goes through the hardware layer's checked copies: a bad
//! address is an error (`EFAULT`), never a kernel fault.

use alloc::vec::Vec;

use jk_core::abi::errno::Errno;
use jk_hal::addr::{PAGE_SIZE, PhysAddr};
use jk_hal::user;

/// Brings the pages of `addr..addr + len` that are not there yet, for
/// reading or for writing. A copy takes its pages as it goes, except one
/// that has to be read from a file: that can sleep, which the fault
/// handler does not know to be safe and this, called between copies with
/// nothing locked, does. Whether all of them are there now.
pub fn fault_in(addr: usize, len: usize, write: bool) -> bool {
    if !jk_hal::cpu::irqs_enabled() || len == 0 {
        return false;
    }
    let Some(process) = crate::sched::current_process() else {
        return false;
    };
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut page = addr - addr % PAGE_SIZE;
    while page < end {
        if process.space.handle_fault(page, write, false).is_err() {
            return false;
        }
        page += PAGE_SIZE;
    }
    true
}

/// Runs `copy`, a second time if it failed for pages that `fault_in`
/// could bring.
fn copied<T>(
    addr: usize,
    len: usize,
    write: bool,
    mut copy: impl FnMut() -> Result<T, user::BadAddress>,
) -> Result<T, Errno> {
    match copy() {
        Ok(value) => Ok(value),
        Err(_) if fault_in(addr, len, write) => copy().map_err(|_| Errno::EFAULT),
        Err(_) => Err(Errno::EFAULT),
    }
}

/// Reads `N` bytes at `addr`.
pub fn read<const N: usize>(addr: usize) -> Result<[u8; N], Errno> {
    let mut out = [0u8; N];
    copied(addr, N, false, || user::copy_in(&mut out, addr))?;
    Ok(out)
}

/// Writes `bytes` at `addr`.
pub fn write(addr: usize, bytes: &[u8]) -> Result<(), Errno> {
    copied(addr, bytes.len(), true, || user::copy_out(addr, bytes))
}

pub fn read_u32(addr: usize) -> Result<u32, Errno> {
    read::<4>(addr).map(u32::from_le_bytes)
}

/// Reads an aligned word in one atomic load.
pub fn load_u32(addr: usize) -> Result<u32, Errno> {
    copied(addr, 4, false, || user::load_u32(addr))
}

/// Stores `new` in the aligned word at `addr` if it holds `expected`,
/// atomically. Returns what the word held.
pub fn compare_exchange_u32(addr: usize, expected: u32, new: u32) -> Result<u32, Errno> {
    copied(addr, 4, true, || {
        user::compare_exchange_u32(addr, expected, new)
    })
}

pub fn read_u64(addr: usize) -> Result<u64, Errno> {
    read::<8>(addr).map(u64::from_le_bytes)
}

pub fn read_usize(addr: usize) -> Result<usize, Errno> {
    read_u64(addr).map(|v| v as usize)
}

pub fn write_u32(addr: usize, value: u32) -> Result<(), Errno> {
    write(addr, &value.to_le_bytes())
}

pub fn write_u64(addr: usize, value: u64) -> Result<(), Errno> {
    write(addr, &value.to_le_bytes())
}

/// The `u64` at byte offset `at` of `bytes`.
pub fn get_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

/// The `u32` at byte offset `at` of `bytes`.
pub fn get_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

/// Stores `value` at byte offset `at` of `bytes`.
pub fn put_u64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

/// Stores `value` at byte offset `at` of `bytes`.
pub fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// Reads a `struct timespec` and returns it in nanoseconds. A negative
/// time or a nanosecond field out of range is `EINVAL`.
pub fn read_timespec(addr: usize) -> Result<u64, Errno> {
    let raw = read::<16>(addr)?;
    let (sec, nsec) = (get_u64(&raw, 0) as i64, get_u64(&raw, 8) as i64);
    if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
        return Err(Errno::EINVAL);
    }
    Ok((sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(nsec as u64))
}

/// Writes `ns` nanoseconds as a `struct timespec`.
pub fn write_timespec(addr: usize, ns: u64) -> Result<(), Errno> {
    let mut out = [0u8; 16];
    put_u64(&mut out, 0, ns / 1_000_000_000);
    put_u64(&mut out, 8, ns % 1_000_000_000);
    write(addr, &out)
}

/// Reads a NUL-terminated string of at most `max` bytes (without the NUL).
/// A longer one is `ENAMETOOLONG`.
pub fn read_cstr(addr: usize, max: usize) -> Result<Vec<u8>, Errno> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 64];
    loop {
        // Read up to the end of the page: the string may end right before
        // an unmapped one.
        let at = addr + out.len();
        let n = chunk.len().min(4096 - at % 4096);
        copied(at, n, false, || user::copy_in(&mut chunk[..n], at))?;
        match chunk[..n].iter().position(|&b| b == 0) {
            Some(end) => {
                out.extend_from_slice(&chunk[..end]);
                return if out.len() > max {
                    Err(Errno::ENAMETOOLONG)
                } else {
                    Ok(out)
                };
            }
            None => out.extend_from_slice(&chunk[..n]),
        }
        if out.len() > max {
            return Err(Errno::ENAMETOOLONG);
        }
    }
}

/// The memory a read or write system call transfers to or from: one buffer
/// or the pieces of an `iovec` array, consumed front to back.
pub struct UserIo {
    pieces: Vec<(usize, usize)>,
    index: usize,
    offset: usize,
    remaining: usize,
    done: usize,
    /// The caller holds something that reading a file needs: a page that
    /// is not there fails the copy, and the caller brings it.
    atomic: bool,
    /// A buffer of the kernel instead of the application's memory, for a
    /// transfer between two files (`sendfile`). Its bytes from `done` on
    /// are the ones still to move.
    kernel: Option<Vec<u8>>,
}

/// Most pieces an `iovec` array may have (`IOV_MAX`).
pub const IOV_MAX: usize = 1024;

impl UserIo {
    /// A single buffer.
    pub fn buffer(addr: usize, len: usize) -> Self {
        // One call moves less than 2 GiB, as on Linux.
        let len = len.min(0x7fff_f000);
        Self {
            pieces: alloc::vec![(addr, len)],
            index: 0,
            offset: 0,
            remaining: len,
            done: 0,
            atomic: false,
            kernel: None,
        }
    }

    /// A buffer of the kernel: what is written to it lands in `buf`, what
    /// is read from it comes from `buf`. [`UserIo::into_kernel`] gives it
    /// back.
    pub fn kernel(buf: Vec<u8>) -> Self {
        let len = buf.len();
        Self {
            pieces: Vec::new(),
            index: 0,
            offset: 0,
            remaining: len,
            done: 0,
            atomic: false,
            kernel: Some(buf),
        }
    }

    /// The buffer of [`UserIo::kernel`].
    pub fn into_kernel(self) -> Vec<u8> {
        self.kernel.unwrap_or_default()
    }

    /// The part of the kernel's buffer the next `len` bytes move through,
    /// counted as moved.
    fn kernel_span(&mut self, len: usize) -> core::ops::Range<usize> {
        let n = len.min(self.remaining);
        let start = self.done;
        self.remaining -= n;
        self.done += n;
        start..start + n
    }

    /// The `count` pieces of the `iovec` array at `iov`.
    pub fn iovec(iov: usize, count: usize) -> Result<Self, Errno> {
        if count > IOV_MAX {
            return Err(Errno::EINVAL);
        }
        let mut pieces = Vec::with_capacity(count);
        let mut total = 0usize;
        for i in 0..count {
            let raw = read::<16>(iov + i * 16)?;
            let (base, len) = (get_u64(&raw, 0) as usize, get_u64(&raw, 8) as usize);
            total = total
                .checked_add(len)
                .filter(|t| *t <= isize::MAX as usize)
                .ok_or(Errno::EINVAL)?;
            pieces.push((base, len));
        }
        Ok(Self {
            pieces,
            index: 0,
            offset: 0,
            remaining: total.min(0x7fff_f000),
            done: 0,
            atomic: false,
            kernel: None,
        })
    }

    /// Bytes not yet transferred.
    pub fn remaining(&self) -> usize {
        self.remaining
    }

    /// Bytes transferred so far.
    pub fn done(&self) -> usize {
        self.done
    }

    /// Whether a copy fails on a page that would have to be read from a
    /// file, for the caller to bring with [`UserIo::fault_in`] once it
    /// holds nothing.
    pub fn set_atomic(&mut self, atomic: bool) {
        self.atomic = atomic;
    }

    /// Brings the page the next byte to transfer is in. Whether it is
    /// there now.
    pub fn fault_in(&self, write: bool) -> bool {
        if self.remaining == 0 || self.kernel.is_some() {
            return false;
        }
        let mut offset = self.offset;
        for (base, size) in &self.pieces[self.index..] {
            if offset < *size {
                return fault_in(base + offset, 1, write);
            }
            offset = 0;
        }
        false
    }

    fn step(
        &mut self,
        mut len: usize,
        write: bool,
        mut copy: impl FnMut(usize, usize, usize) -> Result<(), Errno>,
    ) -> Result<usize, Errno> {
        len = len.min(self.remaining);
        let mut moved = 0;
        while moved < len {
            let (base, size) = self.pieces[self.index];
            if self.offset == size {
                self.index += 1;
                self.offset = 0;
                continue;
            }
            let n = (size - self.offset).min(len - moved);
            let addr = base + self.offset;
            let mut tried = copy(addr, moved, n);
            if tried.is_err() && !self.atomic && fault_in(addr, n, write) {
                tried = copy(addr, moved, n);
            }
            if let Err(e) = tried {
                // The memory may be there up to the end of its page: as
                // on Linux, what can be transferred is, and the call is
                // short instead of failing.
                let whole = PAGE_SIZE - addr % PAGE_SIZE;
                if whole < n && copy(addr, moved, whole).is_ok() {
                    self.offset += whole;
                    self.remaining -= whole;
                    self.done += whole;
                }
                return Err(e);
            }
            self.offset += n;
            moved += n;
            self.remaining -= n;
            self.done += n;
        }
        Ok(moved)
    }

    /// Copies `data` to the application. Returns how much fit.
    pub fn put(&mut self, data: &[u8]) -> Result<usize, Errno> {
        if self.kernel.is_some() {
            let span = self.kernel_span(data.len());
            let n = span.len();
            if let Some(buf) = &mut self.kernel {
                buf[span].copy_from_slice(&data[..n]);
            }
            return Ok(n);
        }
        self.step(data.len(), true, |addr, at, n| {
            user::copy_out(addr, &data[at..at + n]).map_err(|_| Errno::EFAULT)
        })
    }

    /// Copies `len` bytes of the frame at `pa`, from byte `off`, to the
    /// application.
    pub fn put_frame(&mut self, pa: PhysAddr, off: usize, len: usize) -> Result<usize, Errno> {
        if self.kernel.is_some() {
            let span = self.kernel_span(len);
            let n = span.len();
            if let Some(buf) = &mut self.kernel {
                jk_hal::frame::read(pa, off, &mut buf[span]);
            }
            return Ok(n);
        }
        self.step(len, true, |addr, at, n| {
            user::copy_out_frame(addr, pa, off + at, n).map_err(|_| Errno::EFAULT)
        })
    }

    /// Fills `len` bytes of the frame at `pa`, from byte `off`, from the
    /// application. Returns how much there was.
    pub fn take_frame(&mut self, pa: PhysAddr, off: usize, len: usize) -> Result<usize, Errno> {
        if self.kernel.is_some() {
            let span = self.kernel_span(len);
            let n = span.len();
            if let Some(buf) = &self.kernel {
                jk_hal::frame::write(pa, off, &buf[span]);
            }
            return Ok(n);
        }
        self.step(len, false, |addr, at, n| {
            user::copy_in_frame(pa, off + at, addr, n).map_err(|_| Errno::EFAULT)
        })
    }

    /// Fills `buf` from the application. Returns how much there was.
    pub fn take(&mut self, buf: &mut [u8]) -> Result<usize, Errno> {
        if self.kernel.is_some() {
            let span = self.kernel_span(buf.len());
            let n = span.len();
            if let Some(src) = &self.kernel {
                buf[..n].copy_from_slice(&src[span]);
            }
            return Ok(n);
        }
        self.step(buf.len(), false, |addr, at, n| {
            user::copy_in(&mut buf[at..at + n], addr).map_err(|_| Errno::EFAULT)
        })
    }
}
