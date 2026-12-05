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
| Sequential write, 1 MiB calls, `fsync` at the end | 3,355 MiB/s (3,319–3,399) | 3,877 MiB/s (3,756–3,912) | +16% |
| Sequential write, 4 KiB calls, `fsync` at the end | 1,648 MiB/s (1,624–1,678) | 3,166 MiB/s (3,093–3,213) | +92% |
| Sequential read of a 384 MiB file, 1 MiB calls | 5,401 MiB/s (5,260–5,480) | 10,703 MiB/s (10,379–10,880) | +98% |
| Read of a file in memory, 1 MiB calls | 20,107 MiB/s (19,196–20,515) | 25,277 MiB/s (24,225–25,628) | +26% |
| Random read, 4 KiB, file in memory | 1,447 ns (1,431–1,510) | 402 ns (394–715) | 3.6 times faster |
| Random write, 4 KiB, `fsync` at the end | 2,894 ns (2,790–3,009) | 2,203 ns (2,146–2,253) | 24% faster |
| Random write, 4 KiB, `fdatasync` each | 53.9 µs (52.7–55.7) | 51.9 µs (51.0–54.3) | 4% faster |
| Append 128 bytes, `fsync` each | 84.0 µs (81.3–114.3) | 108.5 µs (105.9–140.7) | **29% slower** |
| Create a 4 KiB file, `sync` at the end | 11.6 µs (11.3–19.3) | 6.7 µs (6.6–7.6) | 42% faster |
| `stat` a file | 749 ns (718–771) | 940 ns (926–980) | **25% slower** |
| Open, read and close a 4 KiB file | 9,930 ns (9,815–10,000) | 1,868 ns (1,861–1,912) | 5.3 times faster |
| Remove a file, `sync` at the end | 1,530 ns (1,289–1,587) | 4,501 ns (4,416–5,140) | **2.9 times slower** |

The exit criterion of B3 is to beat the C kernel in sequential and random
writes. It is met on this machine for the four write workloads that end in
one `fsync` and for the write made durable with `fdatasync`; it is not met
for the append made durable with `fsync`, which is 29% slower.

## Where the new kernel is slower, and why

- **Append and `fsync`.** It was 2.3 times slower (191.8 µs) and the
  first explanation given here, the second flush, was wrong: taking that
  flush out saved 9 µs. A trace of QEMU showed where the time went, the
  write of the journal: 90 µs for three blocks against 10 µs for the
  data block. The host alone shows the same with no VM: `pwrite` of
  12 KiB at a place of the image file not written before takes 80 to
  200 µs on this Mac, and 2 µs at a place written before; the journal
  moved to a new place with every transaction. Transactions of a few
  bytes are now one sector, eight to a block (`docs/BURROW.md`), and the
  append costs 108.5 µs. What is left is the second flush, which is the
  promise that a file never shows bytes the application did not write
  (guarantee 4): the data is flushed before the transaction that grows
  the file. With it taken out, which breaks that promise and is not
  what ships, the append takes 88 µs. One flush would be enough if the
  record carried a hash of the bytes it uncovers, verified at replay,
  and writes over those bytes waited for the next record; not made.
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
- A transaction of a few bytes took three blocks of the journal; it
  takes one sector. Append with `fsync` each 191.8 µs to 108.5 µs.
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
