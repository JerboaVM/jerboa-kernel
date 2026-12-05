//! The console and the character devices every program expects.

use alloc::vec::Vec;
use core::any::Any;

use jk_core::abi::errno::Errno;
use jk_core::abi::stat::{S_IFCHR, S_IFREG, Stat, makedev};

use super::File;
use crate::uaccess::UserIo;

/// Most bytes moved through a kernel buffer at a time.
const CHUNK: usize = 4096;

fn char_device(major: u32, minor: u32, mode: u32) -> Stat {
    Stat {
        ino: u64::from(major) << 8 | u64::from(minor),
        mode: S_IFCHR | mode,
        nlink: 1,
        rdev: makedev(major, minor),
        blksize: 4096,
        ..Stat::default()
    }
}

/// Reads everything `io` offers and hands it to `sink` in pieces.
fn drain(io: &mut UserIo, mut sink: impl FnMut(&[u8])) -> Result<usize, Errno> {
    let mut chunk = [0u8; CHUNK];
    while io.remaining() > 0 {
        match io.take(&mut chunk) {
            Ok(n) => sink(&chunk[..n]),
            // What was written before the bad address counts, as on Linux.
            Err(e) if io.done() == 0 => return Err(e),
            Err(_) => break,
        }
    }
    Ok(io.done())
}

/// Fills `io` with what `source` produces.
fn fill(io: &mut UserIo, mut source: impl FnMut(&mut [u8])) -> Result<usize, Errno> {
    let mut chunk = [0u8; CHUNK];
    while io.remaining() > 0 {
        let n = io.remaining().min(CHUNK);
        source(&mut chunk[..n]);
        match io.put(&chunk[..n]) {
            Ok(_) => {}
            Err(e) if io.done() == 0 => return Err(e),
            Err(_) => break,
        }
    }
    Ok(io.done())
}

/// The VM's console: output goes to the serial port, input is always at
/// its end. It is not a terminal: there is nobody typing.
pub struct Console;

impl File for Console {
    fn read(&self, _io: &mut UserIo, _nonblock: bool) -> Result<usize, Errno> {
        Ok(0)
    }

    fn write(&self, io: &mut UserIo, _nonblock: bool) -> Result<usize, Errno> {
        drain(io, jk_hal::console::write)
    }

    fn stat(&self) -> Stat {
        char_device(5, 1, 0o620)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// `/dev/null`.
pub struct Null;

impl File for Null {
    fn read(&self, _io: &mut UserIo, _nonblock: bool) -> Result<usize, Errno> {
        Ok(0)
    }

    fn write(&self, io: &mut UserIo, _nonblock: bool) -> Result<usize, Errno> {
        Ok(io.remaining())
    }

    fn stat(&self) -> Stat {
        char_device(1, 3, 0o666)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// `/dev/zero`.
pub struct Zero;

impl File for Zero {
    fn read(&self, io: &mut UserIo, _nonblock: bool) -> Result<usize, Errno> {
        fill(io, |buf| buf.fill(0))
    }

    fn write(&self, io: &mut UserIo, _nonblock: bool) -> Result<usize, Errno> {
        Ok(io.remaining())
    }

    fn stat(&self) -> Stat {
        char_device(1, 5, 0o666)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// `/dev/urandom` and `/dev/random`.
pub struct Random;

impl File for Random {
    fn read(&self, io: &mut UserIo, _nonblock: bool) -> Result<usize, Errno> {
        fill(io, crate::random::fill)
    }

    fn write(&self, io: &mut UserIo, _nonblock: bool) -> Result<usize, Errno> {
        // Written bytes would be mixed into the pool; they are accepted.
        Ok(io.remaining())
    }

    fn stat(&self) -> Stat {
        char_device(1, 9, 0o666)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A file the kernel writes itself from what the host told it, such as
/// `/etc/resolv.conf`: read-only, and the same for as long as the VM runs.
pub struct Text(pub Vec<u8>);

impl File for Text {
    fn seekable(&self) -> bool {
        true
    }

    fn size(&self) -> Result<u64, Errno> {
        Ok(self.0.len() as u64)
    }

    fn read_at(&self, io: &mut UserIo, offset: u64) -> Result<usize, Errno> {
        let rest = usize::try_from(offset)
            .ok()
            .and_then(|at| self.0.get(at..))
            .unwrap_or(&[]);
        let n = rest.len().min(io.remaining());
        io.put(&rest[..n])
    }

    fn write_at(&self, _io: &mut UserIo, _offset: Option<u64>) -> Result<(usize, u64), Errno> {
        Err(Errno::EBADF)
    }

    fn stat(&self) -> Stat {
        Stat {
            ino: 2,
            mode: S_IFREG | 0o444,
            nlink: 1,
            size: self.0.len() as u64,
            blksize: 4096,
            ..Stat::default()
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
