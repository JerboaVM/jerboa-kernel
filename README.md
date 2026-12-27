# Jerboa kernel

The guest kernel of [Jerboa](https://jerboa.dev): it runs one Linux
application per virtual machine, on x86_64 and ARM64, and is written in
Rust. It replaces the C kernel in the `jerboa` repository once it reaches
parity (see `docs/DESIGN.md` and the roadmap in
`../ROADMAP-vmm-kernel.md`).

The kernel is under development. `CHANGELOG.md` says what works today.

## Requirements

- Rust through `rustup`; the toolchain and targets are pinned in
  `rust-toolchain.toml` and installed on first use.
- QEMU 9 or newer (`qemu-system-aarch64`, `qemu-system-x86_64`).
- Optional: `aarch64-linux-gnu-gcc` or `x86_64-linux-gnu-gcc` to build the
  glibc test programs. Tests that need a missing compiler are reported as
  skipped.

## Commands

```bash
cargo test -p jk-core                  # host tests of formats and algorithms
cargo xtask build --arch all           # the kernel and the test programs
cargo xtask test                       # the suite under QEMU, both architectures
cargo xtask test --arch aarch64 --filter std
cargo xtask run hello-std one two      # boot a test program on the host's architecture
cargo xtask run --arch x86_64 ./a-static-linux-binary -- arguments
cargo xtask run --gdb hello-std        # wait for a debugger (docs/DEBUGGING.md)
cargo xtask powercut 400 1             # 400 steps, seed 1: every disk a power cut could leave
cargo xtask syscalls                   # regenerate docs/SYSCALLS.md
(cd fuzz && cargo +nightly fuzz run burrow corpus/burrow seeds/burrow -- -max_total_time=60)
```

`cargo xtask run` exits with the program's exit status.

The kernel to give a VMM, and to `jerboad --jerboa-kernel`, is
`target/<target>/release/jkernel.boot`: the build without its debug
sections. `jkernel` beside it keeps them, for gdb and for
`cargo xtask symbolize`.

A guest of the host's architecture runs with hardware virtualization (HVF on
macOS, KVM on Linux); the other one is emulated and an order of magnitude
slower.

## Layout

| Path | Contents |
|---|---|
| `crates/core` | Formats and algorithms without hardware: no `unsafe`, tested on the host |
| `crates/hal` | Everything that needs `unsafe`: boot, page tables, traps, context switch |
| `crates/kernel` | The kernel proper, in safe Rust |
| `crates/image` | The linked kernel image |
| `xtask` | Build, run and test driver |
| `user` | Test programs |
| `fuzz` | Fuzz targets for what the kernel reads that someone else wrote (`cargo-fuzz`, nightly) |
| `wasm` | Experimental: the kernel as WebAssembly, its host in JavaScript and its tests |
| `docs` | Design, debugging, the list of system calls |

## Licence

Apache-2.0. The kernel has no third-party dependencies.
