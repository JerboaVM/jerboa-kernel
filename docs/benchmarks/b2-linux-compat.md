# B2 measurements: the paths every program uses

`user/bench` times the kernel paths that every application exercises. It
prints the median of seven rounds in nanoseconds per operation.

```bash
cargo xtask run --release bench
```

## 2026-12-04, Apple M-series, macOS 26, QEMU 11 with HVF, ARM64, 4 vCPUs, 256 MiB

| Operation | ns/op | min | max |
|---|---:|---:|---:|
| System call (`getppid`) | 74.9 | 73.4 | 81.9 |
| `clock_gettime` through the vDSO | 13.0 | 12.5 | 13.3 |
| Pipe round trip between two threads | 3,769.8 | 3,744.1 | 3,873.4 |
| Pipe write + read of 4 KiB, one thread | 1,011.3 | 1,007.6 | 1,024.9 |
| `mmap` + touch + `munmap`, one page | 764.2 | 759.0 | 835.8 |
| Page faults over 256 mapped pages | 79,052.1 (309 per page) | 78,116.6 | 80,941.7 |
| Thread create + join | 7,144.4 | 7,018.6 | 7,333.8 |
| Mutex, 4 threads contending | 17.8 | 17.1 | 18.4 |

What the measurements changed:

- The pipe copied its buffer one byte at a time: 9.7 µs for 4 KiB. It now
  moves whole slices, and the copy to and from the application moves 32
  bytes per iteration on ARM64: 1.0 µs.

## Not measured

- The same program on the C kernel. It needs an image with a TFS root, and
  the new kernel cannot yet boot from a disk, so the two would not run the
  same way; the comparison is made in B3, when both boot the same program
  from a block device.
- x86_64: only TCG is available on the development machine, and emulated
  timings say nothing about the kernel.
- KVM and WHP hosts.
