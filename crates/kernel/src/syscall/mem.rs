//! Memory mappings.

use jk_core::abi::errno::Errno;
use jk_hal::addr::{PAGE_SIZE, USER_END};

use super::{Caller, SysResult};
use jk_core::abi::stat::S_IFREG;

use crate::fs::share::ShareFile;
use crate::mm::shm::{self, MemFile};
use crate::mm::{Backing, Inherit, Perm, Place};
use crate::process;
use crate::uaccess;

const MAP_SHARED: usize = 0x01;
const MAP_PRIVATE: usize = 0x02;
const MAP_FIXED: usize = 0x10;
const MAP_SHARED_VALIDATE: usize = 0x03;
const MAP_TYPE: usize = 0x0f;
const MAP_ANONYMOUS: usize = 0x20;
const MAP_32BIT: usize = 0x40;
const MAP_HUGETLB: usize = 0x4_0000;
/// The flags a mapping that asks to have them checked may bring: all
/// that `MAP_SHARED` alone would take or ignore. Not `MAP_SYNC`: writes
/// to a file here are not durable by themselves.
const MAP_CHECKED: usize = 0x3_fff3;
const MAP_FIXED_NOREPLACE: usize = 0x10_0000;

pub fn mmap(c: &Caller, a: [usize; 6]) -> SysResult {
    let (addr, len, prot, flags) = (a[0], a[1], a[2], a[3]);
    if !a[5].is_multiple_of(PAGE_SIZE) {
        return Err(Errno::EINVAL);
    }
    if flags & MAP_TYPE == MAP_SHARED_VALIDATE {
        if flags & MAP_ANONYMOUS != 0 {
            return Err(Errno::EINVAL);
        }
        if flags & !MAP_CHECKED != 0 {
            return Err(Errno::EOPNOTSUPP);
        }
    }
    if flags & MAP_HUGETLB != 0 {
        // Huge pages are set apart by who administers a machine: here
        // nobody did, and there are none.
        return Err(if flags & MAP_ANONYMOUS != 0 {
            Errno::ENOMEM
        } else {
            Errno::EINVAL
        });
    }
    let file = if flags & MAP_ANONYMOUS == 0 {
        let file = c.process.files.get(a[4])?;
        if file.file.as_any().is::<ShareFile>() {
            return map_share_file(c, &file, a);
        }
        if let Some(memory) = file.file.as_any().downcast_ref::<MemFile>() {
            return map_memory(c, &file, memory.object.clone(), a);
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
    if flags & (MAP_PRIVATE | MAP_SHARED) == 0 {
        return Err(Errno::EINVAL);
    }
    if len == 0 {
        return Err(Errno::EINVAL);
    }
    if len > USER_END {
        return Err(Errno::ENOMEM);
    }
    let place = place_of(addr, flags);
    let perm = Perm(prot as u8 & 7);
    let Some((node, writable)) = file else {
        // Shared anonymous memory is only different from private once
        // there can be a second process to share it with.
        let backing = if flags & MAP_SHARED != 0 && process::fork_allowed() {
            Backing::Memory {
                object: shm::Object::new(len.next_multiple_of(PAGE_SIZE) as u64),
                offset: 0,
                shared: true,
            }
        } else {
            Backing::Anonymous
        };
        return c.process.space.map(place, len, perm, backing);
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

fn place_of(addr: usize, flags: usize) -> Place {
    if flags & MAP_FIXED_NOREPLACE != 0 {
        Place::FixedNoReplace(addr)
    } else if flags & MAP_FIXED != 0 {
        Place::Fixed(addr)
    } else if addr != 0 {
        Place::Hint(addr)
    } else if cfg!(target_arch = "x86_64") && flags & MAP_32BIT != 0 {
        // The first 2 GiB, where code can reach with a short jump.
        Place::Below(1 << 31)
    } else {
        Place::Any
    }
}

/// Maps memory that has a descriptor: a file of `/dev/shm`, or what
/// `memfd_create` made.
fn map_memory(
    c: &Caller,
    file: &crate::fs::OpenFile,
    object: alloc::sync::Arc<shm::Object>,
    a: [usize; 6],
) -> SysResult {
    let (addr, len, prot, flags) = (a[0], a[1], a[2], a[3]);
    if flags & (MAP_PRIVATE | MAP_SHARED) == 0 || len == 0 {
        return Err(Errno::EINVAL);
    }
    if len > USER_END {
        return Err(Errno::ENOMEM);
    }
    let shared = flags & MAP_SHARED != 0;
    if !file.readable() || (shared && prot & 2 != 0 && !file.writable()) {
        return Err(Errno::EACCES);
    }
    if (a[5] as u64).checked_add(len as u64).is_none() {
        return Err(Errno::EOVERFLOW);
    }
    c.process.space.map(
        place_of(addr, flags),
        len,
        Perm(prot as u8 & 7),
        Backing::Memory {
            object,
            offset: a[5] as u64,
            shared,
        },
    )
}

/// `memfd_create`: a file of memory with no name.
pub fn memfd_create(c: &Caller, name: usize, flags: usize) -> SysResult {
    const MFD_CLOEXEC: usize = 1;
    const MFD_ALLOW_SEALING: usize = 2;
    if flags & !(MFD_CLOEXEC | MFD_ALLOW_SEALING) != 0 {
        return Err(Errno::EINVAL);
    }
    // The name is for `/proc`, which there is none of; it must be one.
    uaccess::read_cstr(name, 250)?;
    c.process.files.install(
        crate::fs::OpenFile::new(shm::anonymous_file(), crate::fs::O_RDWR),
        flags & MFD_CLOEXEC != 0,
        0,
    )
}

const SHM_RDONLY: usize = 0o10000;
const SHM_RND: usize = 0o20000;
const SHM_REMAP: usize = 0o40000;
const SHM_EXEC: usize = 0o100000;

pub fn shmget(c: &Caller, key: usize, size: usize, flags: usize) -> SysResult {
    shm::segment_get(key as i32, size, flags, c.process.pid).map(|id| id as usize)
}

pub fn shmat(c: &Caller, id: usize, addr: usize, flags: usize) -> SysResult {
    if flags & !(SHM_RDONLY | SHM_RND | SHM_REMAP | SHM_EXEC) != 0 {
        return Err(Errno::EINVAL);
    }
    let id = u32::try_from(id).map_err(|_| Errno::EINVAL)?;
    let addr = if flags & SHM_RND != 0 {
        addr - addr % PAGE_SIZE
    } else {
        addr
    };
    let place = match addr {
        0 if flags & SHM_REMAP != 0 => return Err(Errno::EINVAL),
        0 => Place::Any,
        addr if addr % PAGE_SIZE != 0 => return Err(Errno::EINVAL),
        addr if flags & SHM_REMAP != 0 => Place::Fixed(addr),
        addr => Place::FixedNoReplace(addr),
    };
    let mut perm = Perm::R.0;
    if flags & SHM_RDONLY == 0 {
        perm |= Perm::W.0;
    }
    if flags & SHM_EXEC != 0 {
        perm |= Perm::X.0;
    }
    let object = shm::segment_attach(id, c.process.pid)?;
    let len = object.size() as usize;
    let backing = Backing::Memory {
        object,
        offset: 0,
        shared: true,
    };
    // The table of attachments is held from before the mapping exists
    // until it is written down: a `shmdt` of the address by another
    // thread finds it or does not, never half.
    let mut attached = c.process.attached.lock();
    match c.process.space.map(place, len, Perm(perm), backing) {
        Ok(at) => {
            if let Some((old, _)) = attached.insert(at, (id, len)) {
                // `SHM_REMAP` over another attachment.
                shm::segment_detach(old, c.process.pid);
            }
            Ok(at)
        }
        Err(e) => {
            drop(attached);
            shm::segment_detach(id, c.process.pid);
            // Something is mapped there: as Linux says it.
            Err(if e == Errno::EEXIST { Errno::EINVAL } else { e })
        }
    }
}

pub fn shmdt(c: &Caller, addr: usize) -> SysResult {
    let (id, len) = c
        .process
        .attached
        .lock()
        .remove(&addr)
        .ok_or(Errno::EINVAL)?;
    let _ = c.process.space.unmap(addr, len);
    shm::segment_detach(id, c.process.pid);
    Ok(0)
}

pub fn shmctl(c: &Caller, id: usize, cmd: usize, buf: usize) -> SysResult {
    let id = u32::try_from(id).map_err(|_| Errno::EINVAL)?;
    // Without the flag that asks for the 64-bit layout, which is the
    // only one on these architectures.
    match cmd & !0x100 {
        shm::IPC_RMID => shm::segment_remove(id).map(|()| 0),
        shm::IPC_SET => {
            let raw = uaccess::read::<112>(buf)?;
            shm::segment_set_mode(id, uaccess::get_u32(&raw, 20)).map(|()| 0)
        }
        shm::IPC_STAT => {
            let info = shm::segment_info(id)?;
            // `struct shmid64_ds`: the permissions (48 bytes: key, four
            // owners, mode, sequence), size, three times, two pids, and
            // the attachments.
            let mut out = [0u8; 112];
            uaccess::put_u32(&mut out, 0, info.key as u32);
            uaccess::put_u32(&mut out, 20, info.mode);
            uaccess::put_u64(&mut out, 48, info.size);
            uaccess::put_u64(&mut out, 56, info.attach_time / 1_000_000_000);
            uaccess::put_u64(&mut out, 64, info.detach_time / 1_000_000_000);
            uaccess::put_u64(&mut out, 72, info.change_time / 1_000_000_000);
            uaccess::put_u32(&mut out, 80, info.creator);
            uaccess::put_u32(&mut out, 84, info.last);
            uaccess::put_u64(&mut out, 88, info.attached);
            uaccess::write(buf, &out)?;
            let _ = c;
            Ok(0)
        }
        _ => Err(Errno::EINVAL),
    }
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
    let place = place_of(addr, flags);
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
        return if addr.is_multiple_of(PAGE_SIZE) {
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
    const MADV_REMOVE: usize = 9;
    const MADV_DONTFORK: usize = 10;
    const MADV_DOFORK: usize = 11;
    const MADV_WIPEONFORK: usize = 18;
    const MADV_KEEPONFORK: usize = 19;
    if !addr.is_multiple_of(PAGE_SIZE) {
        return Err(Errno::EINVAL);
    }
    if len == 0 {
        return Ok(0);
    }
    let space = &c.process.space;
    match advice {
        MADV_DONTNEED => space.discard(addr, len).map(|()| 0),
        // Not there, as before Linux 4.5 and in the C kernel. Allocators
        // that are told so use MADV_DONTNEED, which is what it was here
        // anyway; and Redis on ARM64, which forks to test Linux for a bug
        // only when MADV_FREE exists, starts without the fork capability.
        MADV_FREE => Err(Errno::EINVAL),
        MADV_REMOVE => space.punch(addr, len).map(|()| 0),
        MADV_DONTFORK => space.set_inherit(addr, len, Inherit::Nothing).map(|()| 0),
        MADV_WIPEONFORK => space.set_inherit(addr, len, Inherit::Wipe).map(|()| 0),
        MADV_DOFORK | MADV_KEEPONFORK => space.set_inherit(addr, len, Inherit::Copy).map(|()| 0),
        // Read-ahead, huge pages and what a dump has: hints, and nothing
        // a program can tell from their being followed.
        0..=3 | 12..=17 | 20 | 21 | 25 => Ok(0),
        _ => Err(Errno::EINVAL),
    }
}

pub fn mincore(c: &Caller, addr: usize, len: usize, vec: usize) -> SysResult {
    if !addr.is_multiple_of(PAGE_SIZE) {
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
