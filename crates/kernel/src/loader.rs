//! Loading a program: mapping its ELF image and building its first stack.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use jk_core::abi::errno::Errno;
use jk_core::elf::{self, Elf, ElfError, Machine, Segment};
use jk_hal::addr::{PAGE_SIZE, PhysAddr, align_down, align_up};

use alloc::sync::Arc;
use jk_core::abi::stat::S_IFREG;

use crate::fs::disk::{self, Node};
use crate::mm::space::STACK_SIZE;
use crate::mm::{AddressSpace, Backing, Perm, Place};

#[cfg(target_arch = "x86_64")]
const MACHINE: Machine = Machine::X86_64;
#[cfg(any(target_arch = "aarch64", target_family = "wasm"))]
const MACHINE: Machine = Machine::Aarch64;

/// Where a program's image is.
#[derive(Clone)]
pub enum Image {
    /// In memory, put there by the boot loader.
    Memory { addr: PhysAddr, len: usize },
    /// A file on disk.
    File { node: Arc<Node>, len: usize },
}

impl Image {
    /// The program at `path`.
    pub fn open(path: &str) -> Result<Image, Errno> {
        let root = disk::root().ok_or(Errno::ENOENT)?;
        let start = disk::Tree::Disk(root.clone(), disk::ROOT);
        disk::resolve(start, path.as_bytes(), true, |target| {
            // A program is mapped from the page cache, which a folder of
            // the host has none of: programs are in the image or a volume.
            let disk::Target::Disk(vol, found) = target else {
                return Err(Errno::EACCES);
            };
            let (ino, kind) = found.entry.ok_or(Errno::ENOENT)?;
            if kind != S_IFREG {
                return Err(Errno::EACCES);
            }
            // The size as the cache has it: the file may have just been
            // written.
            let stat = vol.stat(ino)?;
            if stat.mode & 0o111 == 0 {
                return Err(Errno::EACCES);
            }
            Ok(Image::File {
                node: vol.node(ino, kind),
                len: stat.size as usize,
            })
        })
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Image::Memory { len, .. } | Image::File { len, .. } => *len,
        }
    }

    pub(crate) fn read(&self, off: usize, buf: &mut [u8]) -> Result<(), LoadError> {
        let end = off
            .checked_add(buf.len())
            .ok_or(LoadError::Elf(ElfError::Truncated))?;
        if end > self.len() {
            return Err(LoadError::Elf(ElfError::Truncated));
        }
        match self {
            Image::Memory { addr, .. } => {
                jk_hal::frame::read_phys(PhysAddr(addr.0 + off as u64), buf)
            }
            Image::File { node, .. } => {
                let mut done = 0;
                while done < buf.len() {
                    match node.read((off + done) as u64, &mut buf[done..]) {
                        Ok(n) if n > 0 => done += n,
                        Ok(_) => return Err(LoadError::Elf(ElfError::Truncated)),
                        Err(e) => return Err(LoadError::Map(e)),
                    }
                }
            }
        }
        Ok(())
    }
}

/// Why a program could not be loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadError {
    /// The image is not a program this kernel can run.
    Elf(ElfError),
    /// The program needs a dynamic loader, which needs a file system.
    NeedsInterpreter,
    /// The dynamic loader the program names cannot be opened.
    Interpreter(Errno),
    /// Mapping the program failed.
    Map(Errno),
    /// Arguments and environment do not fit the stack.
    TooManyArguments,
    /// A WebAssembly program, which the host does not take or this
    /// machine does not run.
    Program,
}

/// What a loaded program starts with.
pub struct Start {
    pub entry: usize,
    pub sp: usize,
    /// Address of the signal-return code.
    pub sigreturn: usize,
}

const AT_NULL: usize = 0;
const AT_PHDR: usize = 3;
const AT_PHENT: usize = 4;
const AT_PHNUM: usize = 5;
const AT_PAGESZ: usize = 6;
const AT_BASE: usize = 7;
const AT_ENTRY: usize = 9;
const AT_UID: usize = 11;
const AT_EUID: usize = 12;
const AT_GID: usize = 13;
const AT_EGID: usize = 14;
const AT_HWCAP: usize = 16;
const AT_HWCAP2: usize = 26;
const AT_CLKTCK: usize = 17;
const AT_SECURE: usize = 23;
const AT_RANDOM: usize = 25;
const AT_EXECFN: usize = 31;
const AT_SYSINFO_EHDR: usize = 33;

/// The piece of a program file read at a time.
const COPY_CHUNK: usize = 256 * 1024;

/// Most bytes arguments and environment may take.
const MAX_ARG_BYTES: usize = 128 * 1024;

/// An image mapped into an address space.
struct Mapped {
    entry: usize,
    /// Where its program headers are in memory.
    phdr: usize,
    phnum: usize,
    /// The end of its last segment.
    end: usize,
    /// What was added to its addresses.
    bias: usize,
    /// The dynamic loader it asks for, if it is not complete by itself.
    interpreter: Option<String>,
}

/// Most a path of a dynamic loader may be.
const MAX_INTERPRETER: usize = 4096;

/// Maps the segments of `image`. A position-independent one goes where
/// the layout puts programs or, as somebody's dynamic loader
/// (`anywhere`), where there is room.
fn map_image(space: &AddressSpace, image: &Image, anywhere: bool) -> Result<Mapped, LoadError> {
    // Its pages are about to be the program's memory.
    if let Image::File { node, .. } = image {
        node.set_text();
    }
    let mut header = [0u8; Elf::HEADER_SIZE];
    image.read(0, &mut header)?;
    let elf = Elf::parse(&header, MACHINE).map_err(LoadError::Elf)?;
    let mut table = vec![0u8; elf.phdr_bytes()];
    image.read(elf.phoff as usize, &mut table)?;
    let segments: Vec<Segment> = elf
        .segments(&table, image.len() as u64)
        .map_err(LoadError::Elf)?
        .collect();
    let mut interpreter = None;
    if let Some(s) = segments.iter().find(|s| s.kind == elf::PT_INTERP) {
        if s.file_size == 0 || s.file_size as usize > MAX_INTERPRETER {
            return Err(LoadError::Elf(ElfError::BadSegment));
        }
        let mut path = vec![0u8; s.file_size as usize];
        image.read(s.offset as usize, &mut path)?;
        // A C string in the file.
        let len = path.iter().position(|b| *b == 0).unwrap_or(path.len());
        path.truncate(len);
        interpreter =
            Some(String::from_utf8(path).map_err(|_| LoadError::Elf(ElfError::BadSegment))?);
    }
    let loads = || {
        segments
            .iter()
            .filter(|s| s.kind == elf::PT_LOAD && s.mem_size > 0)
    };

    let layout = space.layout();
    let bias = if anywhere {
        // Where all of it fits, found by asking for that much and giving
        // it back: nothing else maps in between, the program has no
        // thread yet.
        if !elf.pie {
            return Err(LoadError::Elf(ElfError::BadSegment));
        }
        let low = loads()
            .map(|s| align_down(s.vaddr as usize, PAGE_SIZE))
            .min()
            .ok_or(LoadError::Elf(ElfError::BadSegment))?;
        let high = loads()
            .map(|s| align_up((s.vaddr + s.mem_size) as usize, PAGE_SIZE))
            .max()
            .unwrap_or(low);
        let at = space
            .map(Place::Any, high - low, Perm::NONE, Backing::Anonymous)
            .map_err(LoadError::Map)?;
        space.unmap(at, high - low).map_err(LoadError::Map)?;
        at - low
    } else if elf.pie {
        layout.pie_base
    } else {
        0
    };
    let mut image_end = 0;
    let mut phdr_addr = 0;
    for s in loads() {
        let vaddr = bias + s.vaddr as usize;
        let start = align_down(vaddr, PAGE_SIZE);
        let end = align_up(vaddr + s.mem_size as usize, PAGE_SIZE);
        let mut perm = Perm::NONE;
        for (flag, p) in [
            (elf::PF_R, Perm::R),
            (elf::PF_W, Perm::W),
            (elf::PF_X, Perm::X),
        ] {
            if s.flags & flag != 0 {
                perm = Perm(perm.0 | p.0);
            }
        }
        // The mapping starts at the page the segment's first byte is in, so
        // it starts that many bytes earlier in the file too. Past the
        // segment's file bytes the pages are zero: that is the .bss.
        let lead = vaddr - start;
        match image {
            Image::Memory { addr, .. } => {
                let backing = Backing::Payload {
                    addr: PhysAddr(addr.0 + s.offset - lead as u64),
                    len: lead + s.file_size as usize,
                };
                space
                    .map(Place::Fixed(start), end - start, perm, backing)
                    .map_err(LoadError::Map)?;
            }
            // The file's pages, from the page cache, as they are touched.
            // A program linked so that its file and its memory do not
            // line up page by page cannot be mapped: it is read whole.
            Image::File { node, .. }
                if s.offset >= lead as u64
                    && (s.offset - lead as u64).is_multiple_of(PAGE_SIZE as u64) =>
            {
                let backing = Backing::File {
                    node: node.clone(),
                    offset: s.offset - lead as u64,
                    len: lead + s.file_size as usize,
                    shared: false,
                    writable: false,
                };
                space
                    .map(Place::Fixed(start), end - start, perm, backing)
                    .map_err(LoadError::Map)?;
            }
            Image::File { .. } => {
                space
                    .map(
                        Place::Fixed(start),
                        end - start,
                        Perm::RW,
                        Backing::Anonymous,
                    )
                    .map_err(LoadError::Map)?;
                let mut buf = vec![0u8; (s.file_size as usize).min(COPY_CHUNK)];
                let mut done = 0;
                while done < s.file_size as usize {
                    let n = (s.file_size as usize - done).min(buf.len());
                    image.read(s.offset as usize + done, &mut buf[..n])?;
                    space
                        .write(vaddr + done, &buf[..n])
                        .map_err(LoadError::Map)?;
                    done += n;
                }
                if perm.0 != Perm::RW.0 {
                    space
                        .protect(start, end - start, perm)
                        .map_err(LoadError::Map)?;
                }
            }
        }
        image_end = image_end.max(end);
        // The program headers are in the segment that holds their file offset.
        if (s.offset..s.offset + s.file_size).contains(&elf.phoff) {
            phdr_addr = vaddr + (elf.phoff - s.offset) as usize;
        }
    }
    if image_end == 0 {
        return Err(LoadError::Elf(ElfError::BadSegment));
    }
    Ok(Mapped {
        entry: bias + elf.entry as usize,
        phdr: phdr_addr,
        phnum: elf.phnum,
        end: image_end,
        bias,
        interpreter,
    })
}

/// Whether the image is a WebAssembly module and not an ELF file.
pub fn is_wasm(image: &Image) -> bool {
    let mut head = [0u8; 4];
    image.read(0, &mut head).is_ok() && head == *b"\0asm"
}

/// Loads a WebAssembly program. Only the kernel that is WebAssembly
/// itself has an engine to run one on.
#[cfg(target_family = "wasm")]
pub fn load_wasm(
    space: &AddressSpace,
    image: &Image,
    args: &[String],
    env: &[String],
) -> Result<Start, LoadError> {
    crate::wasi::load(space, image, args, env)?;
    Ok(Start {
        entry: 0,
        sp: 0,
        sigreturn: 0,
    })
}

#[cfg(not(target_family = "wasm"))]
pub fn load_wasm(
    _space: &AddressSpace,
    _image: &Image,
    _args: &[String],
    _env: &[String],
) -> Result<Start, LoadError> {
    Err(LoadError::Program)
}

/// Maps `image` into `space`, with the dynamic loader it names if it
/// names one, and builds the initial stack with `args` and `env`.
/// `random` fills the 16 bytes the C library seeds itself from.
pub fn load(
    space: &AddressSpace,
    image: Image,
    args: &[String],
    env: &[String],
    random: [u8; 16],
) -> Result<Start, LoadError> {
    let program = map_image(space, &image, false)?;
    let image_end = program.end;
    // A program that is not complete by itself starts in its loader,
    // which finds the program through the auxiliary vector.
    let interpreter = match &program.interpreter {
        None => None,
        Some(path) => {
            if disk::root().is_none() {
                return Err(LoadError::NeedsInterpreter);
            }
            let file = Image::open(path).map_err(LoadError::Interpreter)?;
            let mapped = map_image(space, &file, true)?;
            if mapped.interpreter.is_some() {
                return Err(LoadError::Elf(ElfError::BadSegment));
            }
            Some(mapped)
        }
    };
    let layout = space.layout();
    space.set_brk_start(image_end);

    space
        .map(
            Place::Fixed(layout.stack_top - STACK_SIZE),
            STACK_SIZE,
            Perm::RW,
            Backing::Anonymous,
        )
        .map_err(LoadError::Map)?;
    // The clock functions, and the code signal handlers return through
    // when the program supplies none of its own (ARM64 C libraries never do).
    let vdso = crate::vdso::map(space).map_err(LoadError::Map)?;
    let entry = interpreter.as_ref().map_or(program.entry, |i| i.entry);
    let (uid, gid) = crate::process::starts_as();
    let (hwcap, hwcap2) = crate::arch::hwcaps();
    let aux = [
        (AT_PHDR, program.phdr),
        (AT_PHENT, 56),
        (AT_PHNUM, program.phnum),
        (AT_PAGESZ, PAGE_SIZE),
        (AT_BASE, interpreter.as_ref().map_or(0, |i| i.bias)),
        (AT_ENTRY, program.entry),
        (AT_UID, uid as usize),
        (AT_EUID, uid as usize),
        (AT_GID, gid as usize),
        (AT_EGID, gid as usize),
        (AT_HWCAP, hwcap),
        (AT_HWCAP2, hwcap2),
        (AT_CLKTCK, 100),
        (AT_SECURE, 0),
        (AT_SYSINFO_EHDR, vdso.image),
    ];
    let sp = build_stack(
        space,
        layout.stack_top - layout.stack_skew,
        args,
        env,
        &aux,
        random,
    )?;
    Ok(Start {
        entry,
        sp,
        sigreturn: vdso.sigreturn,
    })
}

/// Lays out the stack a program finds at its entry point, from the top
/// down: the strings, then (16-byte aligned) the auxiliary vector, the
/// environment pointers, the argument pointers and the argument count.
fn build_stack(
    space: &AddressSpace,
    stack_top: usize,
    args: &[String],
    env: &[String],
    aux: &[(usize, usize)],
    random: [u8; 16],
) -> Result<usize, LoadError> {
    let strings: usize = args.iter().chain(env).map(|s| s.len() + 1).sum();
    if strings > MAX_ARG_BYTES {
        return Err(LoadError::TooManyArguments);
    }
    let mut top = stack_top;
    let mut blob = Vec::with_capacity(strings + 16);
    let push = |bytes: &[u8], blob: &mut Vec<u8>| {
        blob.extend_from_slice(bytes);
        blob.len()
    };
    // The strings are written as one block that ends at the stack top; an
    // offset from the block's start becomes an address once its size is known.
    let random_off = push(&random, &mut blob) - 16;
    let mut offsets = Vec::with_capacity(args.len() + env.len());
    for s in args.iter().chain(env) {
        offsets.push(blob.len());
        push(s.as_bytes(), &mut blob);
        push(&[0], &mut blob);
    }
    top -= blob.len();
    let strings_at = top;
    space.write(strings_at, &blob).map_err(LoadError::Map)?;

    let execfn = offsets.first().map_or(0, |o| strings_at + o);
    let mut words: Vec<usize> = Vec::new();
    words.push(args.len());
    words.extend(offsets[..args.len()].iter().map(|o| strings_at + o));
    words.push(0);
    words.extend(offsets[args.len()..].iter().map(|o| strings_at + o));
    words.push(0);
    for &(key, value) in aux {
        words.extend([key, value]);
    }
    words.extend([
        AT_RANDOM,
        strings_at + random_off,
        AT_EXECFN,
        execfn,
        AT_NULL,
        0,
    ]);

    let sp = align_down(top - words.len() * 8, 16);
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    space.write(sp, &bytes).map_err(LoadError::Map)?;
    Ok(sp)
}
