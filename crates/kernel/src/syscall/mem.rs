//! Memory mappings.

use jk_core::abi::errno::Errno;
use jk_hal::addr::{PAGE_SIZE, USER_END};

use super::{Caller, SysResult};
use jk_core::abi::stat::S_IFREG;

use crate::fs::share::ShareFile;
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
        if file.file.as_any().is::<ShareFile>() {
            return map_share_file(c, &file, a);
        }
        let node = file.file.node().ok_or(Errno::ENODEV)?.clone();
        if node.kind != S_IFREG {
            return Err(Errno::ENODEV);
        }
        if !file.readable() {
            return Err(Errno::EACCES);
        }
        // A shared mapping that can be written is a way to write to the
        // file: only for who may.
        if flags & MAP_SHARED != 0 && prot & 2 != 0 && !file.writable() {
            return Err(Errno::EACCES);
        }
        Some((node, file.writable()))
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
    let Some((node, writable)) = file else {
        return c.process.space.map(place, len, perm, Backing::Anonymous);
    };
    let len = len.next_multiple_of(PAGE_SIZE);
    if (a[5] as u64).checked_add(len as u64).is_none() {
        return Err(Errno::EOVERFLOW);
    }
    // Before the mapping exists: a page of it written back or cut off
    // must find this address space.
    node.shared.add_mapper(&c.process.space);
    c.process.space.map(
        place,
        len,
        perm,
        Backing::File {
            node,
            offset: a[5] as u64,
            len,
            shared: flags & MAP_SHARED != 0,
            writable,
        },
    )
}

/// Maps a file of a folder of the host, which has no page cache to map:
/// a private mapping is a copy made now of what the file holds, and a
/// shared one is refused, as Linux refuses it of a file system that
/// cannot map (`ENODEV`).
fn map_share_file(c: &Caller, file: &crate::fs::OpenFile, a: [usize; 6]) -> SysResult {
    let (addr, len, prot, flags) = (a[0], a[1], a[2], a[3]);
    let shared = file
        .file
        .as_any()
        .downcast_ref::<ShareFile>()
        .ok_or(Errno::ENODEV)?;
    if shared.is_dir() || flags & MAP_SHARED != 0 || flags & MAP_PRIVATE == 0 {
        return Err(Errno::ENODEV);
    }
    if !file.readable() {
        return Err(Errno::EACCES);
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
    let len = len.next_multiple_of(PAGE_SIZE);
    let offset = a[5] as u64;
    if offset.checked_add(len as u64).is_none() {
        return Err(Errno::EOVERFLOW);
    }
    // Writable while it is filled, whatever was asked for.
    let perm = Perm(prot as u8 & 7);
    let at = c
        .process
        .space
        .map(place, len, Perm(perm.0 | 3), Backing::Anonymous)?;
    let fill = || -> Result<(), Errno> {
        let mut chunk = alloc::vec![0u8; 64 << 10];
        let mut done = 0;
        // Up to the end of the file: what is past it stays zero.
        while done < len {
            let want = chunk.len().min(len - done);
            let n = shared.read_bytes(offset + done as u64, &mut chunk[..want])?;
            if n == 0 {
                break;
            }
            uaccess::write(at + done, &chunk[..n])?;
            done += n;
        }
        if perm.0 != perm.0 | 3 {
            c.process.space.protect(at, len, perm)?;
        }
        Ok(())
    };
    if let Err(e) = fill() {
        let _ = c.process.space.unmap(at, len);
        return Err(e);
    }
    Ok(at)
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

const MS_ASYNC: usize = 1;
const MS_INVALIDATE: usize = 2;
const MS_SYNC: usize = 4;

/// Makes what was written through shared mappings in a range durable.
/// The whole of each file goes, not only the pages of the range.
pub fn msync(c: &Caller, a: [usize; 6]) -> SysResult {
    let (addr, len, flags) = (a[0], a[1], a[2]);
    if flags & !(MS_ASYNC | MS_INVALIDATE | MS_SYNC) != 0
        || flags & MS_ASYNC != 0 && flags & MS_SYNC != 0
        || addr % PAGE_SIZE != 0
    {
        return Err(Errno::EINVAL);
    }
    if len == 0 {
        return Ok(0);
    }
    let files = c.process.space.shared_files(addr, len)?;
    // Without MS_SYNC the pages are written when the cache next writes:
    // they are dirty already.
    if flags & MS_SYNC != 0 {
        for node in files {
            node.sync(false)?;
        }
    }
    Ok(0)
}
