//! Memory mappings.

use jk_core::abi::errno::Errno;
use jk_hal::addr::{PAGE_SIZE, USER_END};

use super::{Caller, SysResult};
use jk_core::abi::stat::S_IFREG;

use crate::fs::disk;
use crate::mm::{Backing, Perm, Place};
use crate::uaccess;

const MAP_SHARED: usize = 0x01;
const MAP_PRIVATE: usize = 0x02;
const MAP_FIXED: usize = 0x10;
const MAP_ANONYMOUS: usize = 0x20;
const MAP_FIXED_NOREPLACE: usize = 0x10_0000;

pub fn mmap(c: &Caller, a: [usize; 6]) -> SysResult {
    let (addr, len, prot, flags) = (a[0], a[1], a[2], a[3]);
    if a[5] % PAGE_SIZE != 0 {
        return Err(Errno::EINVAL);
    }
    let file = if flags & MAP_ANONYMOUS == 0 {
        let file = c.process.files.get(a[4])?;
        let node = file.file.node().ok_or(Errno::ENODEV)?.clone();
        if node.kind != S_IFREG {
            return Err(Errno::ENODEV);
        }
        if !file.readable() {
            return Err(Errno::EACCES);
        }
        // Without a page cache a mapping is a copy made now. That is what
        // a private mapping is anyway until the file changes; a shared one
        // that can be written would have to reach the file, and cannot.
        if flags & MAP_SHARED != 0 && prot & 2 != 0 {
            return Err(Errno::ENODEV);
        }
        Some(node)
    } else {
        None
    };
    // Shared anonymous memory is only different from private once there is
    // a second process to share it with.
    if flags & (MAP_PRIVATE | MAP_SHARED) == 0 {
        return Err(Errno::EINVAL);
    }
    if len == 0 {
        return Err(Errno::EINVAL);
    }
    if len > USER_END {
        return Err(Errno::ENOMEM);
    }
    let place = if flags & MAP_FIXED_NOREPLACE != 0 {
        Place::FixedNoReplace(addr)
    } else if flags & MAP_FIXED != 0 {
        Place::Fixed(addr)
    } else if addr != 0 {
        Place::Hint(addr)
    } else {
        Place::Any
    };
    let perm = Perm(prot as u8 & 7);
    let Some(node) = file else {
        return c.process.space.map(place, len, perm, Backing::Anonymous);
    };
    let space = &c.process.space;
    let addr = space.map(place, len, Perm::RW, Backing::Anonymous)?;
    let filled = (|| {
        let mut buf = alloc::vec![0u8; len.min(256 * 1024)];
        let mut done = 0;
        while done < len {
            let want = (len - done).min(buf.len());
            let n = node
                .vol
                .lock()
                .fs
                .read(node.ino, (a[5] + done) as u64, &mut buf[..want])
                .map_err(disk::errno)?;
            if n == 0 {
                // Past the end of the file the pages stay zero.
                break;
            }
            space.write(addr + done, &buf[..n])?;
            done += n;
        }
        if perm.0 != Perm::RW.0 {
            space.protect(addr, len.next_multiple_of(PAGE_SIZE), perm)?;
        }
        Ok(())
    })();
    match filled {
        Ok(()) => Ok(addr),
        Err(e) => {
            let _ = space.unmap(addr, len);
            Err(e)
        }
    }
}

pub fn mprotect(c: &Caller, addr: usize, len: usize, prot: usize) -> SysResult {
    if len == 0 {
        return if addr % PAGE_SIZE == 0 {
            Ok(0)
        } else {
            Err(Errno::EINVAL)
        };
    }
    c.process
        .space
        .protect(addr, len, Perm(prot as u8 & 7))
        .map(|()| 0)
}

pub fn mremap(c: &Caller, a: [usize; 6]) -> SysResult {
    const MREMAP_MAYMOVE: usize = 1;
    const MREMAP_FIXED: usize = 2;
    let (old, old_len, new_len, flags, new_addr) = (a[0], a[1], a[2], a[3], a[4]);
    if flags & !(MREMAP_MAYMOVE | MREMAP_FIXED) != 0
        || (flags & MREMAP_FIXED != 0 && flags & MREMAP_MAYMOVE == 0)
    {
        return Err(Errno::EINVAL);
    }
    let fixed = (flags & MREMAP_FIXED != 0).then_some(new_addr);
    c.process
        .space
        .remap(old, old_len, new_len, flags & MREMAP_MAYMOVE != 0, fixed)
}

pub fn madvise(c: &Caller, addr: usize, len: usize, advice: usize) -> SysResult {
    const MADV_DONTNEED: usize = 4;
    const MADV_FREE: usize = 8;
    if addr % PAGE_SIZE != 0 {
        return Err(Errno::EINVAL);
    }
    if len == 0 {
        return Ok(0);
    }
    match advice {
        // Both give the pages back now. MADV_FREE may do it later; doing
        // it at once is one of the behaviours it allows.
        MADV_DONTNEED | MADV_FREE => c.process.space.discard(addr, len).map(|()| 0),
        // Read-ahead, huge pages, dump and fork hints: nothing to do.
        0..=3 | 9..=21 | 25 => Ok(0),
        _ => Err(Errno::EINVAL),
    }
}

pub fn mincore(c: &Caller, addr: usize, len: usize, vec: usize) -> SysResult {
    if addr % PAGE_SIZE != 0 {
        return Err(Errno::EINVAL);
    }
    if len == 0 {
        return Ok(0);
    }
    if !c.process.space.is_mapped(addr, len) {
        return Err(Errno::ENOMEM);
    }
    let pages = len.div_ceil(PAGE_SIZE);
    let ones = [1u8; 256];
    let mut done = 0;
    while done < pages {
        let n = (pages - done).min(ones.len());
        uaccess::write(vec + done, &ones[..n])?;
        done += n;
    }
    Ok(0)
}

pub fn membarrier(cmd: usize) -> SysResult {
    // MEMBARRIER_CMD_QUERY: the mask of supported commands, none. Callers
    // (the Go and Java runtimes, musl) then use their own fallback.
    if cmd == 0 { Ok(0) } else { Err(Errno::EINVAL) }
}
