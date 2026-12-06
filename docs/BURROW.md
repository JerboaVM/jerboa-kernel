# Burrow: the file system

Burrow is the file system of images and volumes for the Jerboa kernel. The
code is `crates/core/src/burrow`; it is safe Rust without hardware, so the
kernel, the host tools and the tests run the same implementation.

It replaces TFS, the file system of the C kernel. An existing TFS image or
volume is converted on the host with `burrow convert` (see "From TFS"
below); the kernel does not read TFS.

## What it promises

These are the guarantees an application can rely on. Each one is checked by
the crash bench (`crates/core/src/block/crash.rs`), which rebuilds every
disk a power cut could leave during a workload and mounts it.

1. **After a crash the file system is consistent.** Mounting replays the
   journal and finishes interrupted removals; what is left passes the full
   check (`Fs::check`) as if nothing had happened. No `fsck` is needed and
   none runs at boot.
2. **Namespace operations are atomic.** `create`, `mkdir`, `link`,
   `symlink`, `unlink`, `rmdir`, `rename` and `truncate` each happen
   entirely or not at all. After a crash the tree is as it was after some
   operation: never between two steps of one.
3. **What `fsync`, `fdatasync` and `sync` returned is on the disk**: the
   data and the names that lead to it.
4. **A file never shows data the application did not write.** A file that
   grew holds the bytes written, or it did not grow. A hole reads as zeros.
5. **An overwrite in place is not atomic.** Bytes written over existing
   bytes of a file are, after a crash and until an `fsync` returned, the
   old ones or the new ones sector by sector (512 bytes). This is what
   Linux file systems give, and what databases are written for.
6. **A disk that fails stops the file system.** After a failed write or
   flush nothing more is written and every later `fsync` fails: the
   application is never told that data is safe when it may not be.

What it does not promise: order between different files without `fsync`
(operations reach the disk in the order they were made, in groups, but a
crash may lose the most recent ones), and atomicity of a `write` that spans
several blocks.

## Design

- **Data in place, found through extents.** Each file has a B+tree of
  extents keyed by logical block; the root (nine extents) is in the inode.
  A file written in order is one extent. A random overwrite is one write to
  the device and no metadata.
- **Metadata through a journal.** Changes to inodes, directories, extent
  nodes and the block bitmap are grouped in transactions. A transaction is
  written to a ring of blocks with a keyed hash and is valid only whole.
  Blocks are copied to their places later, by a checkpoint.
- **A small transaction is one sector.** Most transactions change a few
  bytes of a few blocks: a size and two times in an inode, a bit of the
  bitmap, a name in a directory. Those are written as the bytes that
  changed and where they go, in 512 bytes, instead of the blocks whole
  with a block before and a block after. A sector is written whole or not
  at all, so the record needs no commit block. An append made durable
  with `fsync` went from 12 KiB of journal to 512 bytes. It matters most
  on a host where a write to a part of the image it has not touched yet is
  slow: on macOS, 80 to 200 µs for 12 KiB at a new place against 2 µs at
  one written before, and the journal moves to a new place every time.
- **Data before the metadata that points at it.** A transaction that maps
  new blocks, or grows a file over bytes written in place, is written only
  after the device has been flushed. So a transaction found after a crash
  never points at data that was lost. A transaction that carries neither
  (an overwrite plus a time stamp) needs one flush, not two.
- **A short append travels in its transaction.** A file that grows inside
  a block it already has, by few enough bytes to fit the sector of a small
  transaction, is the append of a record to a log. Its transaction carries
  those bytes as well as the new size, so nothing has to be flushed before
  it: the page and the sector of journal are sent together and one flush
  covers both. After a crash, mounting puts the bytes of the journal's
  last transaction where they go. Only the last: a transaction is written
  once the one before is durable, and the flush that made it so covered
  its data too. So that the copy never comes back over newer bytes, a
  block is not written in place with other bytes where the last
  transaction carries some until another transaction has been made
  durable after it, an empty one if need be (`Fs::before_write`). That
  costs a program that appends a record and then writes over that very
  record, with nothing in between, the flush the append saved; a program
  that only appends, or writes over anything else, pays nothing.
- **Freed blocks wait.** A block freed by a transaction is not handed out
  again until that transaction is durable; a freed metadata block waits
  until the journal no longer holds a copy of it, because replaying an old
  copy would overwrite its new owner. Freed extents of 64 KiB or more are
  discarded on the device once they can be reused.
- **Room is taken when the application writes.** The kernel's page cache
  asks where a write will go (`Fs::place`): blocks the file has, or blocks
  reserved then, each run holding back one more block for the extent that
  will map it. So a full disk is an error from `write`, not from a
  writeback nobody is waiting for. Later the cache writes the pages in
  place and one transaction maps them and sets the size (`Fs::written`).
- **Checksums at the edges of memory.** The checksum of an inode, a
  directory block or an extent node is verified the first time it is used
  after it was read from the disk, and computed when the transaction that
  changed it is committed. Between the two the block is in memory and the
  engine is its only writer, so a lookup or a second change to the same
  block does not pay for one. What reaches the journal and the disk always
  carries its checksum, and what comes from them is never used unverified.
- **One writer of metadata.** The engine runs under one lock. A commit is
  prepared under the lock, written without it and completed under it, so
  the application keeps running while the journal is written.

## Format, version 1

Little-endian. Blocks of 4 KiB. Block numbers are 64 bits; a file's logical
block numbers are 32 bits (files up to 16 TiB).

| Blocks | Contents |
|---|---|
| 0, 1 | Superblock, two copies, each in the first 512 bytes |
| 2 | Root block |
| 3 … | Block bitmap, one bit per block |
| then | Journal: header block and ring |
| rest | Inodes, directories, extent nodes and data |

### Superblock (512 bytes, written by `format` only)

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | `BURROWFS` |
| 8 | 4 | version (1) |
| 12 | 4 | block size (4096) |
| 16 | 8 | blocks in the file system |
| 24 | 8 | bitmap blocks |
| 32 | 8 | first journal block |
| 40 | 8 | journal blocks |
| 48 | 16 | UUID |
| 64 | 32 | label, zero padded |
| 96 | 8 | creation time, ns |
| 104 | 4 | features a reader must know to mount |
| 108 | 4 | features a reader must know to write |
| 508 | 4 | CRC-32C of bytes 0–507 |

### Root block (journaled)

`BROT`, CRC-32C at bytes 4–7 (computed with the field as zero, as in every
metadata block below), then: inodes in the inode file (`u32`), inodes in
use, head of the free-inode list, head of the orphan list, next
generation. The inode of the inode file is at byte 256.

### Inodes

256 bytes, sixteen per block of the inode file. Inode 0 does not exist, 1
is the inode file, 2 is the root directory.

| Offset | Size | Field |
|---|---|---|
| 0 | 2 | mode (type and permissions; 0 = free) |
| 2 | 2 | flags (bit 0: the body is a symlink target) |
| 4 | 4 | link count |
| 8, 12 | 4, 4 | uid, gid |
| 16 | 8 | size in bytes |
| 24 | 8 | blocks allocated |
| 32–63 | 4 × 8 | access, modification, change and creation times, ns |
| 64 | 4 | generation |
| 68 | 4 | next inode of the free or orphan list |
| 72 | 4 | parent directory (directories) |
| 76 | 4 | device numbers (device nodes) |
| 80 | 1 | on the orphan list |
| 96 | 152 | extent root, or symlink target up to 152 bytes |
| 252 | 4 | CRC-32C of the inode number and bytes 0–251 |

### Extents

An entry is 16 bytes: logical block (`u32`), length (`u32`, 0 in an index
entry, at most 2^30), physical block (`u64`). The root in the inode is a
depth (`u16`), a count (`u16`) and up to nine entries from byte 8. A node
block is `BEXT`, CRC, depth, count, owner inode, and up to 255 entries from
byte 16. Depth 0 is a leaf. Trees are at most six levels deep.

### Directories

A directory is a file of whole blocks. A block is `BDIR`, CRC, and records
that fill it: inode (`u32`, 0 = free space), record size (`u16`, multiple
of 8), name length (`u8`), type (`u8`, the `DT_*` value), name. `.` and
`..` are not stored. Free space is zeros after its record's size: a name
that was removed does not stay on the disk, and the check refuses a block
where one does. The kernel keeps the names of a directory it has searched
in memory, with the room each block has, so lookups do not scan.

### Journal

The first block of the journal holds the header in its first 512 bytes:
`BJNL`, sequence number and ring position of the oldest transaction that
still matters, CRC-32C at 508. The other blocks are a ring.

A transaction is one or more chunks (a descriptor block `BTXD` with
sequence number, count, a "more follows" flag and up to 508 target block
numbers; then the blocks) and a commit block `BTXC` with the sequence
number, the block count and, at byte 24, the SipHash-2-4 of every
descriptor and block of the transaction, keyed with the UUID and creation
time.

A transaction of at most eight blocks whose changes fit is one sector
instead (`BTXM`): the number of runs (`u16` at 4), the bytes of the record
in use (`u16` at 6), the sequence number, the time, the SipHash-2-4 of the
bytes in use at 24 (computed with the field as zero, same key); then per
run the block (`u64`), the offset in it and the length (`u16` each); then
the bytes of every run, in order. A run replaces those bytes of the block
as the transactions before left it. A run with bit 15 of its offset set
holds data of a file instead: bytes the transaction adds to the file, to
be put in that block of data, which is never one below the first data
block, and only if no transaction follows this one. A block whose earlier contents are not
in the journal or in its place, such as one just allocated, cannot be
written this way, and its transaction is written whole.

Up to eight such sectors follow each other in one block of the ring, with
consecutive sequence numbers. What comes after them, of either kind,
starts at the next block; so does the tail when a checkpoint moves it.

The hash is not a CRC on purpose: an inode ends in its own CRC-32C, which
makes a CRC-32C over a block of inodes independent of what they contain. A
block of inodes torn by a crash would have gone unnoticed.

## Images

An image is a Burrow disk that also says what to run. The manifest is
outside the file system, in the rest of the two blocks that start with a
copy of the superblock (sectors 1 to 7 and 9 to 15), so the application
cannot change it and a damaged copy has another. Format and rules:
`crates/core/src/manifest.rs`.

```
burrow mkfs app.img --from ROOTFS --size 1G \
    --program /usr/bin/app --arg --port --arg 80 \
    --env HOME=/root --cwd /srv --user 1000:1000 --fork 16
burrow manifest app.img [--json]   # what it runs
burrow dump app.img DIR            # the tree back, into an empty DIR
```

`mkfs` refuses an image whose program is not an executable file of the
tree or whose directory is not a directory, and an image whose manifest
does not fit (3564 bytes of records), and leaves nothing in either case.
`--fork N` is the capability of the processes phase: without it the
program cannot make processes.

At start the kernel reads the manifest before it runs anything. Without
arguments from the host it runs the program the image names with its
arguments, in its directory, as its user. What the command line says
wins over the image, one setting at a time; the environment is the
image's, then the command line's, then the host's, name by name. A
manifest whose two copies are damaged stops the boot (status 125): the
kernel does not guess what to run. A disk without a manifest is a disk
of data and boots as before.

`dump` writes the files of an image into an empty directory without
following anything out of it: names with `/` or that are `.` or `..`
are refused, files are created new, holes stay holes, and modes, times
and hard links are kept. `burrow convert` writes the program, arguments
and environment of a C kernel image into the manifest of the new one.

### The system calls a program makes

`mkfs` and `convert` read the program's code for the system calls it
makes and warn of those the kernel does not have; `burrow syscalls
PROGRAM...` lists them all, with what the kernel does with each. The
image is made all the same: a program may never reach a call it links.

A call is found when its number is an immediate set right before the
trap (`mov x8, #n` or `orr x8, xzr, #n` … `svc #0`; `mov eax, n` …
`syscall`), or given as the first argument to Go's `syscall.Syscall6`
and the functions like it, which are found by the symbol table or, in a
stripped Go program, by `.gopclntab`. A number taken from a register or
from memory is counted, not read, and a dynamically linked program's
calls are in its C library, which is not read: the list holds calls the
program certainly makes, not every call it may make. Not warned of:
what starts or prepares another program (`execve`, `mount`, `chroot`,
`unshare` and the like, which Go links with `os/exec`; one program per
VM), what programs do without when told ENOSYS (`splice`,
`copy_file_range`, `fchmodat2`), and administration of the machine
(`sethostname`, `settimeofday`, `adjtimex`, `syslog`, `acct`), which the
host does for a VM. Code: `crates/core/src/abi/uses.rs`,
`tools/burrow/src/calls.rs`; fuzz target `uses`.

## From TFS

```
burrow tfs info OLD.img          # label, UUID, what it holds, the manifest
burrow tfs ls OLD.img            # every name
burrow convert OLD.img NEW.img   # copy and verify; OLD.img is only read
```

`OLD.img` is a volume or an image of the C kernel (its root; `--boot` for
the boot partition). The new image has the size of the source unless
`--size` says otherwise, and its label and UUID. After the copy both are
read again and compared byte by byte, and the new image is checked; a
difference, a damaged source or an image too small leave no `NEW.img`.

What is not carried is printed: the names of unix sockets, and extended
attributes, for which the conversion stops unless `--drop-attributes` is
given. `docs/DESIGN.md` ("TFS volumes") has the rest: what is kept, and
that a converted volume does not go back to the C kernel.

The reader (`crates/core/src/tfs.rs`) is tested against
`tools/burrow/tests/fixtures`: a volume the C kernel's `mkfs` made and a
file system the C kernel itself wrote, with the list of sums the program
that wrote it left. `fuzz/fuzz_targets/tfs.rs` fuzzes it.

## Limits of version 1

- No hole punching and no preallocation without writing (`fallocate` with
  `PUNCH_HOLE` or `KEEP_SIZE`). The extent format reserves the bit.
- No extended attributes, no access control lists, no quotas.
- A directory's blocks are returned only when the directory is removed.
- The block bitmap is read whole at mount: 32 KiB per GiB.
- A checkpoint runs under the file system's lock.

## Testing

`cargo test -p jk-core burrow`. The randomized tests take a seed count from
`BURROW_SOAK` for longer runs. Bugs the bench has found are listed next to
the test that found them (`tests.rs`), and their seeds stay in the suite.

`cargo xtask powercut [STEPS [SEED]]` checks guarantees 1 to 5 under the
kernel: the writes of a VM are recorded by QEMU and every disk a power cut
could have left between two of them is mounted and compared with what the
program had been promised by then. `cd fuzz && cargo +nightly fuzz run
burrow` mounts and uses images whose metadata was damaged.
