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
| Sequential write, 1 MiB calls, `fsync` at the end | 3,265 MiB/s (2,644–3,313) | 3,807 MiB/s (3,214–3,868) | +17% |
| Sequential write, 4 KiB calls, `fsync` at the end | 1,618 MiB/s (1,385–1,675) | 3,317 MiB/s (3,020–3,387) | +105% |
| Sequential read of a 384 MiB file, 1 MiB calls | 5,294 MiB/s (1,989–5,337) | 10,348 MiB/s (6,511–10,478) | +95% |
| Read of a file in memory, 1 MiB calls | 20,319 MiB/s (19,652–20,694) | 27,881 MiB/s (25,618–28,823) | +37% |
| Random read, 4 KiB, file in memory | 1,461 ns (1,441–1,515) | 406 ns (398–430) | 3.6 times faster |
| Random write, 4 KiB, `fsync` at the end | 2,906 ns (2,809–3,109) | 2,190 ns (2,167–2,524) | 25% faster |
| Random write, 4 KiB, `fdatasync` each | 53.8 µs (52.0–60.8) | 52.5 µs (50.3–56.2) | 2% faster |
| Append 128 bytes, `fsync` each | 84.7 µs (81.6–90.6) | 81.1 µs (78.3–198.5) | 4% faster |
| Create a 4 KiB file, `sync` at the end | 11.6 µs (11.3–19.6) | 5.6 µs (5.6–6.3) | 51% faster |
| `stat` a file | 756 ns (734–796) | 671 ns (663–679) | 11% faster |
| Open, read and close a 4 KiB file | 10,000 ns (9,869–10,400) | 1,616 ns (1,591–1,639) | 6.2 times faster |
| Remove a file, `sync` at the end | 1,559 ns (1,329–1,639) | 2,633 ns (2,547–2,673) | **1.7 times slower** |

The exit criterion of B3 is to beat the C kernel in sequential and random
writes. It is met on this machine for every write workload measured: the
four that end in one `fsync`, the write made durable with `fdatasync` and
the append made durable with `fsync`. The last two are within a few
percent, less than the spread between runs: what is measured there is the
flush of the host. One run of the fifteen took 198 µs per append on the
new kernel; the next lowest was under 90.

## 2026-12-06, EC2 m7i-flex.large, x86_64, nested KVM, EBS gp3

Measured by the VMM's project with kernel `d671045`: Ubuntu 24.04, QEMU
8.2.2, fifteen interleaved runs, median with the lowest and highest. The C
kernel on QEMU with KVM as the daemon starts it on Linux (`pc` machine,
`-drive if=virtio`); the new kernel on QEMU with KVM (`q35`) and on Spark.
Four vCPUs were asked of a host with two. The raw logs are in
`contract/results/b3-x86_64-kvm-d671045/`.

| Workload | C, QEMU | new, QEMU | new, Spark | new on QEMU | new on Spark |
|---|---:|---:|---:|---|---|
| sequential write, 1 MiB calls, fsync at the end | 164 MiB/s (161–164) | 162 MiB/s (161–163) | 150 MiB/s (147–150) | -1% | -9% |
| sequential write, 4 KiB calls, fsync at the end | 125 MiB/s (125–125) | 126 MiB/s (126–126) | 126 MiB/s (126–126) | +1% | +0% |
| sequential read of the large file, 1 MiB calls | 2,263 MiB/s (2,201–2,321) | 2,983 MiB/s (2,737–3,023) | 3,416 MiB/s (3,141–3,539) | +32% | +51% |
| read of a file in memory, 1 MiB calls | 9,675 MiB/s (9,272–11,040) | 7,762 MiB/s (6,069–8,218) | 5,883 MiB/s (4,205–6,651) | -20% | -39% |
| random read, 4 KiB, file in memory | 3,777 ns (3,693–6,227) | 863 ns (818–882) | 918 ns (888–1,095) | 4.38× faster | 4.11× faster |
| random write, 4 KiB, fsync at the end | 10.9 µs (9.8–12.5) | 11.1 µs (10.7–12.2) | 13.5 µs (13.1–15.9) | **1.02× slower** | **1.24× slower** |
| random write, 4 KiB, fdatasync each | 575.9 µs (554.4–640.3) | 557.3 µs (536.9–620.8) | 528.5 µs (502.8–1,085.4) | 1.03× faster | 1.09× faster |
| append 128 bytes, fsync each | 854.2 µs (808.1–1,261.3) | 782.2 µs (709.9–1,351.9) | 1,092.9 µs (678.7–1,473.3) | 1.09× faster | **1.28× slower** |
| create a 4 KiB file, sync at the end | 34.7 µs (33.4–36.8) | 18.9 µs (17.7–24.1) | 20.4 µs (19.5–25.1) | 1.84× faster | 1.70× faster |
| stat a file | 2,431 ns (2,323–2,493) | 1,774 ns (1,689–2,021) | 1,800 ns (1,714–1,875) | 1.37× faster | 1.35× faster |
| open, read and close a 4 KiB file | 26.1 µs (25.4–200.7) | 4,494 ns (4,398–4,611) | 4,526 ns (4,401–4,709) | 5.81× faster | 5.77× faster |
| remove a file, sync at the end | 5,491 ns (5,299–6,231) | 6,961 ns (6,567–7,844) | 6,892 ns (6,721–7,147) | **1.27× slower** | **1.26× slower** |
The writes that end in one `fsync` tie: the EBS volume sets their speed,
not the kernel, so **on this host the exit criterion is neither confirmed
nor refuted**. A run with the image in the host's memory was asked for.
What does not depend on the disk goes as on the Mac, with two exceptions
to look at: reading a file already in memory with 1 MiB calls is 20%
slower here (and its spread is wide), and removing files is again slower
(1.27 times).

## Where the new kernel is slower, and why

- **Remove.** 1.1 µs more per file. On the host the file system's part of
  unlinking and freeing a file is 1.3 µs and its share of the `sync` 0.5;
  what the kernel adds around them (the walk of the path, the pages of
  the file, the list of files to free) was not profiled in the VM.

## Where it was slower, and what was done

- **Append and `fsync`.** It was 2.3 times slower (191.8 µs), then 29%
  (108.5 µs) once transactions of a few bytes took one sector instead of
  three blocks: a trace of QEMU had shown 90 µs for the journal's three
  blocks, because a write to a place of the image file the host has not
  written before takes 80 to 200 µs on this Mac against 2 µs at a place
  written before, and the journal moved on with every transaction. What
  was left was a second flush, the promise that a file never shows bytes
  the application did not write: the data was flushed before the
  transaction that grows the file. Now the transaction carries the bytes
  the file grows by, so there is one flush, and the page and the sector
  of journal travel together (`docs/BURROW.md`). With one flush and the
  two writes one after the other it took 95 µs; together, 81.
- **`stat`.** It was 25% slower (940 ns). Every read of an inode walked
  the extent tree of the inode file to find its block; the place of each
  block is now remembered. On the host, looking a name up and reading its
  inode went from 582 ns to 265.
- **Remove.** It was 2.9 times slower (4.5 µs). Besides the above, the
  root block was encoded three times per file (a count, the head of two
  lists) and is now written once per transaction; and removing a name
  walked its whole directory block and cleared the whole free stretch it
  joined. On the host, 3.9 µs to 1.3.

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
- A short append is carried by its transaction: one flush, and the page
  sent with the journal. 108.5 µs to 81.1 µs.
- The place of each block of inodes is remembered, the root block is
  written once per transaction, and a name is removed without walking or
  clearing more of its block than it held. `stat` 940 ns to 671; remove
  4.5 µs to 2.6.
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
