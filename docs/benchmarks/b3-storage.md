# B3 measurements: files

`user/fbench` times what a program that stores data does: large files
written and read in order, pages read and written all over a file, writes
made durable one by one, and many small files. It uses only the standard
library, so the same binary runs on the C kernel.

```bash
cargo run --release -p burrow -- mkfs disk.img --size 1G --from DIR   # DIR holds an empty work/
cargo xtask run --release --vmm qemu --smp 4 --mem 512 --disk disk.img fbench /work 100
```

The C kernel runs the same binary from an image made with its own `mkfs`,
started as the Jerboa daemon starts it on a Mac (`internal/vm`,
`qemu_native_darwin.go`): `-machine virt,gic-version=3,highmem=on -accel
hvf -cpu host`, the disk as `virtio-blk-pci`.

## 2026-12-05, Apple M5, macOS 26.6, QEMU 11.1 with HVF, ARM64, 4 vCPUs, 512 MiB

Both kernels on the same QEMU, one after the other, fifteen runs each on a
fresh 1 GiB image. Median, with the lowest and highest run. The C kernel is
the local build of `jerboa/kernel` (`PLATFORM=virt`).

| Workload | C kernel | New kernel | |
|---|---:|---:|---|
| Sequential write, 1 MiB calls, `fsync` at the end | 3,421 MiB/s (3,210–3,480) | 3,820 MiB/s (3,639–3,909) | +12% |
| Sequential write, 4 KiB calls, `fsync` at the end | 1,751 MiB/s (1,548–1,805) | 3,262 MiB/s (3,229–3,401) | +86% |
| Sequential read of a 384 MiB file, 1 MiB calls | 5,602 MiB/s (5,303–5,842) | 10,975 MiB/s (10,809–11,116) | +96% |
| Read of a file in memory, 1 MiB calls | 20,790 MiB/s (19,403–21,288) | 25,790 MiB/s (24,700–26,631) | +24% |
| Random read, 4 KiB, file in memory | 1,414 ns (1,387–1,450) | 394 ns (381–415) | 3.6 times faster |
| Random write, 4 KiB, `fsync` at the end | 2,870 ns (2,753–2,940) | 2,240 ns (2,148–2,327) | 22% faster |
| Random write, 4 KiB, `fdatasync` each | 53.9 µs (52.3–56.9) | 51.5 µs (50.4–53.6) | 4% faster |
| Append 128 bytes, `fsync` each | 83.1 µs (81.0–85.3) | 191.8 µs (186.2–435.6) | **2.3 times slower** |
| Create a 4 KiB file, `sync` at the end | 11.3 µs (11.2–19.1) | 6.9 µs (6.6–10.5) | 39% faster |
| `stat` a file | 727 ns (705–784) | 922 ns (906–958) | **27% slower** |
| Open, read and close a 4 KiB file | 9,784 ns (9,639–10,300) | 1,827 ns (1,805–1,904) | 5.4 times faster |
| Remove a file, `sync` at the end | 1,524 ns (1,492–1,831) | 4,324 ns (4,094–5,568) | **2.8 times slower** |

The exit criterion of B3 is to beat the C kernel in sequential and random
writes. It is met on this machine for the four write workloads that end in
one `fsync` and for the write made durable with `fdatasync`; it is not met
for the append made durable with `fsync`.

## Where the new kernel is slower, and why

- **Append and `fsync`.** A trace of QEMU's device shows the C kernel
  making two writes and one flush per append, and the new kernel two writes
  and two flushes. The second flush is the promise that a file never shows
  bytes the application did not write (`docs/BURROW.md`, guarantee 4): the
  data is flushed before the transaction that grows the file is written.
  A flush on this machine takes about 40 µs. One flush would be enough if
  the transaction carried a checksum of the bytes it uncovers, verified at
  replay; that is a change of the journal's format and is not made.
- **`stat`.** 0.2 µs more per call. Not profiled in the VM; on the host
  the file system's part (look up a name and read its inode) is 0.5 µs.
- **Remove.** Unlinking a file with nobody using it puts it on the list of
  removed files and takes it off again, two more inode writes than needed.

## What the measurements changed

Each line is a commit, with the figure of this benchmark before and after.

- Checksums of metadata blocks were verified on every lookup and computed
  on every change; they are now verified when a block is read and computed
  when it is committed. `stat` 30 µs to 0.9 µs, create 158 µs to 29 µs,
  remove 155 µs to 4.2 µs.
- A write-back held the file locked while the disk worked. Random write
  with `fsync` at the end 4.4 µs to 2.2 µs; sequential write in 1 MiB
  calls 2,648 to 3,729 MiB/s.
- Finding a file's dirty pages looked at all its pages, and `fdatasync`
  wrote a transaction for the time of the change. Random write with
  `fdatasync` each 135 µs to 52 µs.
- A `sync` wrote each file in a transfer of its own. Create 29.6 µs to
  6.9 µs.
- The benchmark hung in 4 of 25 runs: a request that waited for room in
  the disk's queue was not woken when the device gave room back
  (`disk-churn-narrow-queue`).

## Not measured

- Spark. Its flush is the durable one the contract asks for
  (`F_FULLFSYNC`) and costs about 3 ms on this machine against 40 µs for
  QEMU's `fsync`, so figures do not compare across monitors, and the C kernel's
  `fsync` fails there with `EIO` after a large write (reported in
  `contract/kernel-requests.md`).
- x86_64: only TCG is available on the development machine.
- KVM and WHP hosts, and real disks: an image file on a laptop's SSD says
  how the kernels compare, not what a server will do.
- More than one writer. The benchmark has one thread.
- A disk larger than memory by more than a factor of two, and an image
  that is not fresh.
