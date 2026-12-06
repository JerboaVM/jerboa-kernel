# Design

The Jerboa kernel runs one Linux application per virtual machine. It is
written in Rust from an empty directory: it is not a port of the C kernel in
`jerboa/kernel` (derived from Nanos), which is read only to learn what images
and volumes look like and what applications came to rely on. This document
fixes the decisions the rest of the work builds on. A decision that changes
is changed here first.

## What the kernel is for

- One application per VM, with the Linux system call ABI, on x86_64 and ARM64.
- No shell and no `exec` of another binary. `fork` without `exec` is a
  capability an image declares in its signed manifest; it is off by default
  (phase B6).
- One virtual hardware target: the VMM contract in `../contract`
  (`machine.md`, `control.md`). No legacy virtio, no PIC or PIT, no BIOS, no
  second console. What the kernel needs from the contract is written in
  `../contract/kernel-requests.md`.
- Until the Jerboa VMM boots guests, QEMU stands in as the reference
  hardware, configured as the contract describes. The few places where QEMU
  differs are listed in `kernel-requests.md` section 2 and marked in the code.

## Crates

```
crates/core     jk-core     formats and algorithms, no hardware, no unsafe; runs on the host
crates/hal      jk-hal      the only crate that contains unsafe code
crates/kernel   jk-kernel   the kernel proper, safe Rust
crates/image    jk-image    the linked kernel: linker scripts and the upcall glue
xtask                       build, run under QEMU, test suite, generated docs
user/                       test programs (a separate workspace: they build for Linux)
```

| Crate | `unsafe` | Lines today | What belongs there |
|---|---|---|---|
| `jk-core` | forbidden | 10,700 | Parsers of bytes someone else produced (device tree, ELF, later the disk and wire formats), allocators' bookkeeping, the system call table. Everything is tested on the host with `cargo test`, and every parser gets a fuzz target. |
| `jk-hal` | allowed, each block with a `SAFETY` comment | 6,400 | Boot, page tables, context switch, trap entry, the heap, access to frames and to user memory, MMIO, and later DMA and virtqueue rings. |
| `jk-kernel` | forbidden | 10,300 | Scheduler, address spaces, processes, system calls, and later file systems, network and drivers above the ring. |
| `jk-image` | `no_mangle` exports only | 100 | The functions the HAL calls up into, forwarded to `jk-kernel`. |

`#![forbid(unsafe_code)]` in `jk-core` and `jk-kernel` makes the rule a
compile error rather than a convention. The HAL offers safe interfaces
(`PageTable`, `Frame`, `Context`, `copy_in`/`copy_out`, `Mmio`) whose
soundness does not depend on how the kernel uses them; where an interface
cannot be made safe it stays inside the HAL. The roadmap's list of what may
be unsafe (page tables, context switch, DMA, virtqueues) is the HAL's table
of contents.

The HAL calls the kernel through a small set of functions declared
`unsafe extern "Rust" { safe fn jk_main(...) ... }` and defined in `jk-image`
(`jk_main`, `jk_syscall`, `jk_user_fault`, `jk_timer`, `jk_irq`, the frame
allocator hooks). The dependency therefore points one way: the kernel
depends on the HAL, never the reverse.

No external crates. A dependency is added only when it replaces a
substantial amount of code that is not specific to this kernel, and only
under a permissive licence (MIT, Apache-2.0, BSD, ISC, Zlib). Nothing under
the GPL, nothing under the MPL, and no code from Asterinas.

## Build

- Stable Rust, pinned in `rust-toolchain.toml`. No nightly features: the
  kernel must build with the compiler a contributor already has.
- Kernel targets `aarch64-unknown-none-softfloat` and `x86_64-unknown-none`.
  The kernel never touches floating-point or vector registers, so a trap
  does not have to save them; the application's are saved when a thread is
  switched out.
- Frame pointers everywhere: the panic backtrace and the debugger rely on them.
- `cargo xtask` is the one entry point: `build`, `run`, `test`, `syscalls`,
  `symbolize`.

## Address space

Both architectures use 48-bit addresses with 4 KiB pages and four levels.

| Range | Use |
|---|---|
| `0x0000_0000_0001_0000` – `0x0000_7fff_ffff_f000` | The application |
| `0xffff_8000_0000_0000` | Direct map of all RAM |
| `0xffff_c000_0000_0000` | Kernel stacks: 64 KiB slots, upper half mapped, lower half a guard |
| `0xffff_d000_0000_0000` | Device registers |
| `0xffff_ffff_8000_0000` | The kernel image |

Kernel stack overflow lands in the guard and is reported as such instead of
corrupting a neighbour. Stacks are recycled, never unmapped, so no TLB
shootdown is needed when a thread ends.

## Memory

- Physical frames come from a buddy allocator with a reference count per
  frame from the first day, as the roadmap requires: copy-on-write, the page
  cache and shared memory all need it, and retrofitting it is how kernels
  end up with two kinds of page.
- An address space is a map of non-overlapping mappings plus a page table.
  Pages are mapped on first touch. `PROT_NONE` keeps a page's contents
  without leaving it in the page table. Adjacent anonymous mappings with the
  same permissions merge, so a program that maps page by page does not grow
  the map without bound.
- The kernel heap takes whole frames from the same allocator, with size
  classes up to 2 KiB.
- Free memory goes back to the host (free page reporting, virtio-balloon in
  slot 4, `dev/balloon.rs`). A free block of the allocator is fresh or
  reported; a thread wakes every two seconds, takes the fresh blocks of
  2 MiB and more out of the allocator, hands them to the device, and puts
  them back reported once the device has dropped what was behind them. The
  allocator hands out fresh memory first, so what was reported stays with
  the host while there is other memory, and a block freed next to a
  reported one makes a fresh one, reported again whole. One request takes
  at most half of what is free, and never the last of it: reporting is not
  a reason for an allocation to fail. A device that keeps a request past
  five seconds may still drop that memory, so those blocks are set aside
  for good and reporting stops. The balloon itself (memory the host asks
  for) is not driven.
- An unmap frees the last-level page tables it leaves empty. Kept, each
  held a frame in every 2 MiB a program had mapped, and memory a program
  freed was never a block large enough to report.

## Scheduling

Per-CPU run queues with work stealing, 10 ms time slices, tickless when
idle. Kernel code is not preempted: it runs to a blocking point or back to
the application, which keeps lock rules simple (a spin lock disables
interrupts and is never held across a switch). Thread states change by
compare-and-swap so that a wake-up racing a block is never lost. Timers are
one ordered map with cancellation.

In a virtual machine what costs is leaving it: a CPU that halts, the
interrupt that wakes it, an interrupt sent to another CPU, a write to the
timer. The scheduler is arranged around that:

- A thread woken from a CPU that is about to have nothing to do (an
  interrupt that found it idle, a kernel thread that wakes somebody as the
  last thing before it sleeps) runs on that CPU; no other one is woken for
  it. A kernel thread that goes on working says so (`sched::share`) and
  an idle CPU comes for what waits behind it.
- The timer is written only when the next deadline is earlier than the
  one it is set for. A deadline that moved later costs one interrupt that
  finds nothing due, not a write per change.
- `idle.poll=MICROSECONDS` lets an idle CPU stay awake that long before it
  halts, looking for work itself, so that it need not be interrupted. How
  long it stays awake follows the halts it sees: longer after halts that
  ended soon with work, shorter after long ones, down to nothing. It is
  off unless asked for: what it saves depends on what a halt costs on the
  host, and it takes a processor from the host meanwhile
  (`docs/benchmarks/b4-network.md`).

## Devices

Every device is virtio over PCI with MSI-X, as the machine contract fixes
(`../contract/machine.md`). What a device says is input:

- The hardware layer finds the PCI host (device tree, or ACPI MCFG), hands
  out interrupts a device raises by writing a message (GICv2m on ARM64, a
  local APIC vector on x86_64), and gives drivers memory shared with a
  device (`hal::dma`), reached one volatile access at a time and never
  through a reference.
- The parsing lives in `jk-core`, where it is tested on the host: a
  device's configuration space and capability list (`pci`), and the split
  queue (`virtq`), which keeps its own record of every descriptor so that
  a device that returns what it was never given breaks the queue and
  nothing else.
- Drivers are safe code in `jk-kernel` (`dev/`). A thread hands a request
  to the queue and sleeps; the interrupt handler collects what finished
  and wakes it. The device is told about new requests only when it asks
  to be (event index), because under a hypervisor telling it stops the
  CPU.

## Files

`/` is the Burrow volume on the first disk (`docs/BURROW.md`). The file
system code is `jk-core`'s, the same the host tools and the crash bench
run; the kernel adds a lock a thread can sleep on, paths, open files and
Linux error numbers (`fs/disk.rs`, `syscall/path.rs`).

- A path is resolved under the volume's lock in one go, symbolic links
  included (40 at most), by inode number: no object is made for the
  directories on the way.
- A file in use (open, or a working directory) has one `Node` however many
  descriptors refer to it. A file whose last name is removed while it is
  in use is freed when its node goes; if the machine dies first, the next
  mount frees it.
- Changes nobody synced are committed every five seconds, and all of them
  when the VM stops in an orderly way.

### The page cache

The contents of files live in frames, a map from page number to frame per
file (`fs/cache.rs`). Names and attributes do not: the file system keeps
its own metadata blocks.

- **Read.** Pages in memory are copied to the application from the frame.
  A missing page is read with the run of blocks that follows it, up to 32
  pages, in one request whose buffers are the new frames. A hole is not
  cached: it reads from one shared page of zeros.
- **Write.** The blocks under the pages a write touches are placed first
  (`Fs::place`): the file's own, or blocks reserved now, so a full disk
  is reported by `write`. Then the data is copied into the frames and the
  call returns. A page that is replaced whole is not read first.
- **Writeback.** A file's dirty pages, kept in an index of their own, are
  taken a batch at a time under the file's lock, written in order of
  block without it, as many per request as are contiguous and with eight
  requests in flight, and then one transaction maps the new blocks and
  sets the size (`Fs::written`). While a batch travels its pages stay in
  memory and may be written again, which makes them dirty again;
  write-backs of one file run one at a time, and a truncation or a removal
  waits for the one under way. A `sync` and the flusher send the first
  batch of every file in one transfer. `fdatasync` of bytes written over
  existing ones records nothing: the time of the change waits for the
  next write-back. It runs every five seconds before the commit, and at
  once when dirty pages pass half their limit. The limit is an eighth of
  memory: a writer that finds more waits. Called for being behind, the
  flusher stops at a quarter of the limit and not at nothing: on one
  CPU, writing on until nothing is dirty chases the program that writes,
  a few pages a request, and each request is an exit and a change to
  the file. The dirty pages of a file are kept as runs
  (`jk-core::runset`), so a file written in order costs one entry.
- **What a crash leaves** is the file system's promise (`docs/BURROW.md`),
  because the order of the steps is the one its crash bench runs: place,
  write in place, map. A file grows on disk only over pages already
  written, and the page a file ended in is rewritten whole before the file
  grows past it.
- **Memory.** The cache keeps what it has read for as long as an eighth
  of memory is free, however much of memory that is. Below that the
  flusher lets go of pages the disk has a copy of, all a file can give
  before the next, from the file used longest ago. The file being read
  or written gives up its own pages only when less than a sixteenth is
  free, which is when the flusher did not come in time. A file's pages
  stay when its last descriptor closes.
- **Errors.** A write the disk refuses is recorded on the file and
  returned by its next `fsync`; the pages stay readable while in memory.
- **Memory for programs.** The cache keeps what nobody else asks for
  and its thread trims it. An allocation for a program's page
  that fails does not wait for that thread: the fault evicts clean pages
  itself, writes dirty ones if there are no clean ones, and tries again
  for as long as that frees something. Pages of programs and of the
  cache cannot take the last sixty-fourth of memory, so that the kernel
  has some to do this with.
- **Locks.** A file's cache, then the file system. Code that holds the
  file system's lock never takes a cache: the size and time of a file in
  use are atomics, and a file removed with nobody using it is let go
  after the lock is released.

**Mapped files.** A mapping of a file holds no pages when it is made. A
page that is touched is the cache's own frame, mapped read-only whatever
the mapping allows; the first write to it makes the private copy, as for
any frame with more than one owner. So a mapping costs the pages the
program writes and nothing for those it reads, and a shared mapping sees
what is written to the file afterwards. The cache does not evict a page
that is mapped: it would free nothing, and the mapping would stop
following the file.

Reading the page can sleep, and the fault can come from the kernel copying
to or from the application with a lock held: a `read` into a mapping of
the very file being read holds that file's cache. So the two are apart. A
fault from the application, or from `uaccess` between two copies, may
sleep. A fault inside a copy never does: if the page has to be read, the
copy fails, the caller lets go of what it holds, brings the page
(`uaccess::fault_in`) and copies again. The page cache is the one caller
that copies with a sleeping lock held, and does this itself; every other
copy gets it from `uaccess`.

A page the file ends before is `SIGBUS` to the program that touches it
and `EFAULT` to a system call given it, as on Linux; a file cut short
takes the pages past its new end out of every mapping of it.

**Writing through a shared mapping** is writing to the cache's frame, so
the cache has to know which pages changed without being called. A page
of a shared mapping is writable in the page table only between two
events: the write fault, which gives the page a block on the disk if it
has none (a full disk is `SIGBUS` there, since a store to memory cannot
return an error), marks it dirty and only then lets the program write;
and the write-back that takes it, which removes the right to write from
every address space that maps the file before it clears the mark. What
the program writes while the page travels to the disk faults, marks it
again, and is written another time. A file knows the address spaces that
map it; they are asked under the file's cache lock, which is taken
before an address space's and never after. `msync` with `MS_SYNC` is
`fsync` of each file mapped shared in the range.

Not covered by the power-cut test, whose workload does not map files.

**The program itself** is mapped the same way: each segment of the file
on disk is a private mapping of it, so a program starts having read its
headers and reads the rest as it runs, and one larger than memory runs if
what it touches fits. The page a segment's file bytes end in is a copy
with zeros after them, never the cache's frame: what follows in memory is
the `.bss`, and what follows in the file is not. A segment whose file
offset and address do not line up page by page is read whole, as before.
The file of the running program cannot be opened for writing or
truncated (`ETXTBSY`): its pages are the program's memory.

### Mounts

The host says what goes where in `CONFIG` (`fs/mount.rs`): a volume, by
the slot of its disk or by the label of its file system, or a folder of
the host, by the slot of its device or by its tag, and the path in the
guest. They are set up in the order given, before the program is loaded,
so a mount may go on a path inside an earlier volume.

- **A path that is not there is made**, with every directory above it,
  in the file system it falls in: `run -v` works on a path the image
  never had. On a root that is read-only the path cannot be made, and
  that is said.
- **A mount that cannot be set up is said on the console and the program
  starts without it**: no such disk or folder, no file system the kernel
  reads, a path through a file, the same volume twice. Whether the
  program can run so is the program's to find out.
- A mount covers a directory. The table of what is covered is keyed by
  the directory's volume and inode (`COVERED`), and a walk that reaches a
  covered directory goes on in the root of what covers it; `..` in that
  root leads to the parent of the covered directory. A flag makes the
  check free for a machine with no mounts.
- Each volume has its own lock, journal and device number, and the page
  cache writes back and gives back the pages of all of them. `sync` and
  the orderly shutdown settle every volume.
- A rename or a link from one volume or folder to another is `EXDEV`. A
  mount point is not removed or renamed (`EBUSY`). There is no `mount`
  or `umount` system call: what is mounted is the host's decision, made
  before the program runs.

### Folders of the host

A folder is a virtio-9p device and the kernel is a 9P2000.L client of it
(`contract/machine.md`, section 1.3). The messages are built and read in
`jk-core::p9`, tested on the host and fuzzed (`p9`); `dev/p9.rs` moves
the bytes and `fs/share.rs` is the file system.

- **Nothing of a folder is kept in the guest**: no page cache, no names,
  no attributes. Every read, write and `stat` asks the host, so what
  another machine or the host changes is seen at once, and a write the
  host answered is the host's to keep. The cost is one exit per call;
  a database belongs on a volume.
- A position in a folder is the list of names from its root, and a
  request walks them from the root: a fid is held only for an open file
  or directory. A file renamed on the host while it is open here stays
  the same file, as the server keeps it.
- **Links are followed by the guest**, in its own view: the server never
  follows one. A link with an absolute target leads to the guest's root,
  not the host's, and one that climbs past the top of the folder goes on
  in the directory the folder is mounted on. Nothing a link says can
  name a file of the host outside the folder.
- One request at a time for each folder: the device has one pair of
  buffers of 128 KiB, and a call that moves more is several requests.
- What the host sends is not trusted: an answer that is not the one
  asked for, is cut short or says a length that is not there is `EIO`
  for the call and a line on the console; a device that breaks the
  queue's rules is not used again.
- Limits, each of them said by an error and not by wrong data:
  - `mmap` of a file in a folder is a **private copy made at the call**
    (the whole range is read then); a shared mapping is `ENODEV`. A
    program that needs shared mappings of a file, such as a database
    with a memory-mapped store, needs a volume.
  - A program is not run from a folder (`EACCES`), and a Unix socket is
    not bound in one (`EOPNOTSUPP`).
  - Nothing is mounted on a path inside a folder.
  - Owners are what the host says (Spark: always 0), and changing them
    does nothing there.

## Network

IPv4 with static addresses, as the control channel gives them: TCP, UDP,
ICMP echo, ARP, a loopback, and Unix sockets. No IPv6 (an `AF_INET6`
socket carries IPv4 through mapped addresses), no DHCP, no fragments in
either direction, no raw or packet sockets.

- What is read from the wire is parsed in `jk-core` (`net::wire`), and the
  TCP machine is there too (`net::tcp`): it owns sequence numbers,
  windows, timers and the data that arrived ahead of a hole, and no bytes
  and no socket. It is told what happened and says what to send, with time
  as a number, so the host tests join two of them with a wire that loses,
  repeats and reorders, and the fuzzer drives one with segments nobody
  would send (`net_wire`, `net_tcp`).
- Bytes stay in pages (`net/buf.rs`). What a card receives is handed to
  the socket in the page the device wrote; what a program sends is copied
  once into pages the device then reads where they are. A page acknowledged
  is freed when the device is done with it too.
- One kernel thread receives: it takes packets from the cards and the
  loopback, runs the connections' timers and hands data to sockets. A
  program that writes sends from its own thread. A connection has one
  lock, never held across a copy to or from the program, and two
  connections are never locked together.
- A timer set earlier than the thread's sleep shortens the sleep with a
  kernel timer; the thread is not woken to be told, which with the thread
  on another CPU would be an interrupt per segment sent. A writer that
  waits for room is woken when a third of the buffer is free, the rule
  `poll` reports by, not at every acknowledgement.
- The card is virtio-net with one pair of queues. Checksums and the
  cutting of large segments are left to the device when it offers them.
  Interrupts for what was sent are asked for only while somebody waits for
  room. Several queues are not implemented: the reference monitor offers
  one (`contract/kernel-requests.md`, R10).
- Unix sockets (`net/unix.rs`): stream, datagram and sequenced packet,
  named by a file of the disk or by an abstract name, and `socketpair`.
  Descriptors are not passed over them yet (`SCM_RIGHTS` is refused); that
  comes with B6, where there is a second process to pass them to.
- `/etc/resolv.conf` is served from the name servers the host gave, and
  `/etc/hosts` with `localhost` at 127.0.0.1 and the machine's name at its
  first address, whatever the image has: both are the host's to say.

## Processes

A VM runs one application. Some applications are several processes that
never run another program: a server that forks a worker per connection.
That, and only that, is supported: `fork` without `exec`, as a capability
an image asks for. It is off by default (`fork=N` on the kernel's command
line turns it on, with N the most processes that exist at once, the first
included; B7 puts it in the manifest).

With the capability off the kernel is the one-process kernel it was:
`fork` answers `ENOSYS`, shared anonymous memory is ordinary memory, and
the paths every program takes (system call entry, page faults, switching
threads, futexes) do no work for processes that cannot exist. The price
was measured, see `docs/benchmarks/b6-processes.md`.

- **The table** (`process.rs`). Processes are in a table by number, each
  with its parent and its children under one lock for the whole tree. The
  VM ends when the first process ends, whatever else runs; a child whose
  parent ends becomes the first process's, which is the one that waits
  for it, as `init` would.
- **The copy** (`mm/space.rs`, `hal` paging). `fork` copies the address
  space without copying memory: private pages become read-only in both
  and are copied by the first write of either; the kernel's own writes
  into user memory take the same fault (on x86_64 the kernel honours
  write protection). Only the thread that called exists in the copy.
  Descriptors point at the same open files, so positions and flags are
  shared, as POSIX says.
- **Ending and waiting**. `wait4` and `waitid` wait by process, by group
  or for any child; `SIGCHLD` says who ended and how; a parent that
  ignores it gets no zombies. Signals go to a process, to a group, to
  every process. There are sessions and groups because servers call
  `setsid`; there is no terminal behind them and no stopped state.
- **Shared memory** (`mm/shm.rs`). One kind of object, memory that is
  nobody's private copy, is behind four interfaces: a shared anonymous
  mapping, the files of `/dev/shm`, `memfd_create` and System V segments.
  A futex on such a page is keyed by the object and the offset, not by
  the address, so it is one futex for every process that maps the page;
  a futex the caller declares private keeps the cheap key.
- **Users**. Each process has its real, effective and saved user and
  group. They decide who owns the files it creates and who may signal
  whom; file permissions are not enforced (there is one application, and
  what it may touch is decided by what is put in its image). `user=UID:GID`
  starts the first process as somebody other than root, which is what
  servers that refuse to run as root need.
- **Shared libraries**. A program that names an interpreter gets it
  mapped next to itself and is started through it, so programs linked the
  usual way run as they are, with the libraries of their image.

What does not exist, on purpose: `exec`, `vfork`, `clone` with a mix of
sharing that is neither a thread nor a `fork`, stopped processes and job
control, `ptrace`. A program that needs one of these needs a general
purpose kernel.

File locks are real, because processes that share a file count on them
and so do two opens of a file in one process: `flock`, and the record
locks of `fcntl` both per process and per open file (`fs/lock.rs`; the
rules, which are all in who owns what and when it goes away, are in
`jk-core::filelock` and tested on the host against a model). A program
that takes no locks pays one load when it closes a descriptor. Two
things are missing: a wait that can never end is not detected
(`EDEADLK`), and two opens of one file in a folder of the host do not
exclude each other.

The check is the official PostgreSQL image, unmodified:
`scripts/postgres.sh` builds a disk from it, runs `pgbench` with sixteen
clients, a parallel query, and a power cut under load followed by
recovery.

## Compatibility with what exists today

The rule from the project brief: stay compatible where it costs no
performance; where it does, break it, and say what breaks, why and how to
migrate. The detailed designs are written in the phase that implements them;
these are the decisions that shape earlier phases.

### System calls

The table in `jk-core` (`abi/syscalls.rs`) is the single source for the
dispatcher, for the published list (`docs/SYSCALLS.md`) and, later, for the
check `jerboa build` runs against an image. A call is listed only once the
kernel handles it, with a level (full, partial, stub) and what is missing.
Parity with the roughly 200 calls of the C kernel is a gate for B8.

### Images and the boot manifest

Today an image is a raw disk with a TFS root that holds the program and a
manifest written as a Nanos tuple (`program`, `arguments`, `environment`,
`children`). The new kernel does not read tuples at run time:

- The new image format (B7) is a raw disk with the new file system as root
  and a fixed, versioned manifest block carrying the same information plus
  what the tuple cannot express: the kernel the image was built for and its
  capabilities (`fork`), covered by the image signature.
- Done in B7: the manifest (`jk-core::manifest`) is two copies of a
  versioned list of records next to the two copies of the superblock,
  outside the file system. It holds the program, arguments, environment,
  directory, user and the `fork` capability. Records a reader does not
  know stop the boot unless their kind says they are optional, so an
  old kernel refuses an image that needs what it lacks. Not yet: the
  kernel the image was built for, which the daemon reads (B8).
- Existing images keep working without a rebuild in two ways. During the
  transition the daemon chooses the kernel per image (B8), so an image built
  for the C kernel boots the C kernel. And a host tool converts a TFS image
  to the new format without the build inputs, so an image can move to the
  new kernel without its recipe.

### TFS volumes

A volume outlives images and kernels. The kernel does not mount TFS: it
has one file system, and a volume of the C kernel is converted on the
host before a VM of this kernel uses it.

- The reader is safe Rust in `jk-core` (`tfs.rs`), written from the
  on-disk format. It only reads: the log, the tuples it builds, the
  extents of each file, the partition table of an image. Its one user is
  the host tool; the kernel does not link it.
- `burrow convert TFS IMAGE` copies an image's root (or its boot
  partition) or a volume into a new Burrow image and then reads both
  again and compares them: names, kinds, sizes, every byte, holes, which
  names are one file, times. The source is opened for reading only and
  is never changed. If anything fails no image is left. `burrow tfs info`
  and `burrow tfs ls` show what a TFS file system holds, with the
  manifest of an image.
- Kept: directories, files and their bytes, holes (a run of zeros the C
  kernel wrote out comes back as a hole), symbolic links, hard links,
  modification and access times, the read-only mark of a file (as mode
  `0555`), the label and the UUID, so what names the volume by either
  still finds it.
- Not kept, and said by the tool: the names of unix sockets (they mean
  nothing without the process that bound them) and extended attributes,
  which Burrow does not have; with attributes the conversion stops unless
  `--drop-attributes` is given. TFS has no owners and no modes: files
  come out as `0:0`, `0755`.

Why not a mount in the kernel. It would be a second file system in the
kernel, with a write path (a log of tuples that grows with every change)
that has none of what B3 measured and proved for Burrow, read from disks
somebody else wrote, for the one day a volume changes kernels. A copy
that is verified costs the user one command, or nothing when the daemon
does it (B8).

What this breaks: a volume cannot be attached as it is to a VM of the new
kernel, and a converted volume cannot be attached to a VM of the C
kernel. The way across is the conversion, once, when the image that uses
the volume moves to the new kernel (the daemon does it then, B8, and
keeps the TFS file until the user removes it). The way back is the TFS
file that was kept: what the application wrote after the conversion is
not in it.

### Run-time configuration

Environment, network and mounts arrive today through `fw_cfg` files or boot
arguments, depending on the backend. The contract replaces all of it with
one control channel (`control.md`). The kernel implements only the channel;
the `legacy` VMM profile exists for the C kernel. This is a deliberate
break, invisible to users: the daemon speaks whichever the image's kernel
needs.

The channel is the virtio console in PCI slot 1. Its format (frames of
`u32` length, `u8` type and a body) is parsed in `jk-core::control`, on the
host's tests and under a fuzzer; `dev/port.rs` moves the bytes and
`control.rs` in the kernel decides what they mean.

- On a machine without the console but with a virtio-vsock device,
  Firecracker's, the channel is a stream connection to port `0x4a4b4354`
  ("JKCT") of the host (CID 2), opened when the device is found. The
  frames are the same. `jk-core::vsock` keeps the connection's
  bookkeeping: the kernel offers the host 64 KiB, sends no more than the
  host has room for, asks for room when it has none, and closes the
  channel on a packet that breaks the rules or on the device's transport
  reset. A host that refuses the connection or does not answer within
  five seconds leaves the kernel without a channel.
- A machine without either device runs as before: program and environment
  from the command line, the status on the console.
- With the device, the kernel says `HELLO` before the program is loaded and
  waits five seconds for `CONFIG`. Without an answer, or with one it cannot
  read, it does not start the program and powers off with status 124:
  running with half a configuration is worse than not running.
- From `CONFIG` it takes the wall-clock time, the host name (`uname`) and
  the environment, which replaces key by key what the command line gave.
  The interfaces and name servers configure the network, and the mounts
  are set up before the program is loaded (see Mounts).
- `READY` goes out when the program has its first thread, and `EXIT` with
  the whole 32-bit status after the disk has settled, just before the power
  goes off.
- `SIGNAL` raises that signal on the program. A message type the kernel
  does not know is skipped if its bit 7 is set, as the contract says.
- A frame that breaks the format after the program started closes the
  channel and is said on the console; the program goes on, and its status
  is then only on the console. The host cannot stop a program by sending
  garbage, and cannot make the kernel allocate more than one frame
  (64 KiB).

A message is the device's until it gives it back, and it has five seconds
to: after that the port is given up, as after anything else the device
does wrong, and the program starts, runs or ends without the channel.

The driver negotiates no virtio features. With `EVENT_IDX` the device has
to say again where it wants the next notification after each one it takes;
Spark's console did not, and the second message was never seen. Spark
does now, and the driver was run against it with `EVENT_IDX` negotiated
(a shutdown asked for and answered), but a message every so often gains
nothing from it, and without it a device with that mistake still works.

### Shutdown and exit status

One path: `SHUTDOWN` on the control channel, the signal to the application,
the grace period, sync, `EXIT` with the full 32-bit status, power off.
`SHUTDOWN` is acknowledged at once with its identifier. If the program is
still there when the grace period ends it is killed, and the status is 137
as it would be on Linux. A `SHUTDOWN` that arrives before the program has
started is kept and applied when it has. The kernel also prints
`jk: exit N` before it powers off, for a machine without the channel and
for a person reading the console.

## Testing

- `cargo test -p jk-core`: host tests of every format and algorithm.
- `cargo xtask test`: boots test programs on both architectures and judges
  them by console output and exit status. Failure modes are tests too: a
  program that faults, a kernel that panics. VMs run on QEMU, or on Spark
  (`--vmm spark`), which the tests with devices need on ARM64. Tests that
  boot from a disk build its image with `burrow` and afterwards check the
  image from the host: every structure, and what the guest left in it.
- `cargo test -p burrow`: the image tool against the file system code.
- The crash test bench (B3) is built before the file system: a block device
  that records writes and replays every prefix and reordering the device
  could have exposed, run on the host against the file system code in
  `jk-core`.
- `cargo xtask powercut`: the power cut under the real kernel. QEMU
  records every request the disk is sent (`blklogwrites`) while
  `user/powercut` changes a file, syncs it and only then writes the
  step's number to a ledger block. The record goes through the same
  explorer as the crash bench: each disk a cut could have left is
  mounted, checked, and compared with what the ledger writes before the
  cut had promised. A short run is part of `cargo xtask test`
  (`disk-power-cut`). The record orders requests as the device received
  them, so a write still in flight when a flush arrived counts as
  flushed: the bench in `jk-core` is the exact one, this one covers the
  page cache, the write-back and the driver.
- `fuzz/`: a target per parser of bytes the kernel did not write, run
  with `cargo +nightly fuzz run TARGET corpus/TARGET seeds/TARGET`. `elf`
  (program headers), `fdt` (the device tree), `pci` (a configuration
  space and its capabilities), `virtq` (the driver's side of a queue
  whose memory a hostile device writes between the driver's steps) and
  `burrow` (patches to the metadata of an image that is then mounted,
  walked and changed). Under the fuzzer every checksum is taken as good
  (`cfg(fuzzing)`, `format::sum_matches`), so the damage reaches the code
  that reads structures. An input that found a bug is kept in `seeds/`
  and as a test in `jk-core`.
- `cargo xtask nbench`: two VMs on a switch the harness runs, one serving
  and one measuring (`user/nbench`), for the network figures. `--net-tap
  IF,ADDR/PREFIX[,GATEWAY]` on `run` puts a VM on a tap interface of a
  Linux host instead (QEMU only), and `cargo xtask switch SOCKET` runs the
  switch alone, for a VM of another kernel to join.
- Every phase ends with measurements against the C kernel, recorded in
  `docs/`.

## Phases

The order and exit criteria are the roadmap's (`../ROADMAP-vmm-kernel.md`,
section 6.2). Status is kept in `CHANGELOG.md`.
