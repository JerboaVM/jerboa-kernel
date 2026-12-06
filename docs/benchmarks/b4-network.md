# B4 measurements: the network

`user/nbench` times what a program that talks over TCP does: bulk data in
both directions over one connection and over four, round trips of 1 byte
and of 4 KiB, round trips over eight connections at once, and connections
made, used once and closed. One VM serves, another measures. It uses only
the standard library and never closes one direction alone, which lwIP does
not offer, so the same binary runs on the C kernel.

```bash
cargo xtask nbench --release --arch aarch64 --smp 2 100     # two VMs on the harness switch
cargo xtask nbench --release --arch aarch64 --smp 2 --append 'dump env.NBENCH_ONLY=6' 100   # one measurement, with the counters
```

On Spark (`--vmm spark`) the two VMs are on a switch that behaves as
Jerboa's does on macOS: an MTU of 9000, and the frame that tells Spark
the switch carries whole TSO frames. On QEMU the switch is the plain one,
at 1500.

The C kernel runs the same binary from an image made with its own `mkfs`,
on the same switch (`cargo xtask switch SOCKET`), started as the Jerboa
daemon starts it on a Mac: `-machine virt,gic-version=3,highmem=on -accel
hvf -cpu host`, the card as `virtio-net-pci` on `-netdev stream`, its
address in `-fw_cfg name=opt/uni/network`.

The exit criterion of B4 is to equal or beat lwIP between two VMs and
towards the host. **It is not shown met yet.** What follows is one
machine and one monitor; the measurement that decides is on KVM, with a
tap, and is the Spark project's to run (`contract/results/`).

## 2026-12-06, Apple M5, macOS 26.6, QEMU 11.1 with HVF, ARM64, 2 vCPUs, 256 MiB

Two VMs of the same kernel on the harness switch, a process that copies
frames between two Unix sockets. Three runs each; the median for the new
kernel (commit `474d8e3`). The C kernel gave two runs that completed, and
one of them wandered (37.6 MiB/s for the 1 KiB sends); the better of the
two is shown, which is the comparison least kind to the new kernel.

| Workload | C kernel (lwIP) | New kernel | |
|---|---:|---:|---|
| Send, one connection, 64 KiB calls | 255–295 MiB/s | 304 MiB/s (280–311) | +3% to +19% |
| Receive, one connection | 268–282 MiB/s | 292 MiB/s (290–310) | +4% to +9% |
| Send, one connection, 1 KiB calls | 244 MiB/s | 278 MiB/s (278–291) | +14% |
| Send, four connections at once | 235–267 MiB/s | 262 MiB/s (258–271) | about the same |
| Receive, four connections at once | 233–245 MiB/s | 260 MiB/s (259–271) | +6% |
| Round trip of 1 byte | 57.7 µs | 78.7 µs (78.6–78.8) | **36% slower** |
| Round trip of 4 KiB | 68.6 µs | 78.2 µs (76.4–79.3) | **14% slower** |
| Round trip of 128 bytes, eight connections | 14.5 µs | 13.5 µs (13.4–13.8) | 7% faster |
| Connect, one round trip, close | 174.0 µs | 198.3 µs (190.2–198.7) | **14% slower** |

Neither kernel has a device that cuts large segments here: `-netdev
stream` offers none, so every segment is 1,460 bytes.

## Where the new kernel is slower, and why

The round trip. Counted with `dump`, the new kernel does per round trip
exactly one packet out, one in, one interrupt, one notification to the
device and one halt of the CPU; of the 75 µs, the CPU is halted for 70.
What it does differently from the C kernel on this machine is how the
interrupt arrives: the `virt` machine with GICv3 has no GICv2m, the only
way this kernel takes interrupts as messages on ARM64, so the card uses
its wire, and a wired interrupt costs a read of the device's status
register, one more visit to QEMU per packet on each side. Spark, the
monitor the kernel is made for, gives messages (66 µs there on the same
Mac, with another switch path, so not comparable with the table). Not
measured: how much of the 20 µs that is; whether it remains on KVM, where
both kernels take messages, is what the next measurement says.

`idle.poll=200` (an idle CPU stays awake up to 200 µs before it halts)
takes the round trip of 1 byte to 50–55 µs when it works, below lwIP, and
bulk data down to 230–250 MiB/s: the thread is woken for each packet
instead of for a batch, with twice the interrupts. Its figures also vary
far more from run to run (55 to 96 µs). It is off by default.

## What the measurements changed

- A segment sent woke the network thread, to recompute its sleep for the
  new retransmission timer: with the thread on another CPU, an interrupt
  to that CPU for every `send`, about 61,000 in one run. The sleep is now
  shortened by a kernel timer.
- The network thread, after waking the program for a packet, asked the
  other CPU to come and take it, once per packet; the other CPU woke,
  found nothing and halted again. It now asks only when it stays busy.
  The round trip of 1 byte went from 85.8 to 74.9 µs with these two.
- A writer waiting for room in the send buffer ran once per
  acknowledgement to add one segment. It is woken when a third of the
  buffer is free.

## Not measured

- KVM, x86_64, a tap, and a peer on the host: the Spark project's.
- A device that cuts large segments (TSO) and several queues. The kernel
  uses the first when offered; the second is not implemented.
- UDP and Unix sockets.
