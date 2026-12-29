# The kernel on WebAssembly (experimental)

```sh
wasm/build.sh                                # the kernel, a wasm64 module
cargo xtask test --vmm wasm                  # the suite on it
wasm/suite.sh                                # what only this kernel has
node wasm/run.mjs PROGRAM -- -- PROGRAM ARGS # one machine; see its first lines
wasm/web.sh                                  # what web/index.html needs
```

It needs Node 24 (JavaScript promise integration and 64-bit memories) and
`rustup`; the nightly toolchain and the emulator come by themselves.

The emulator, kwemu, is of the [unkernel](https://github.com/pithings/unkernel)
project. `wasm/kwemu.sh` builds it, unmodified, at the commit
`wasm/kwemu.version` names; `wasm/kwemu.sh update` moves that to the newest
one, and the suite says whether the kernel still agrees with it.

There are two ways to run a program:

- **An unmodified ARM64 Linux binary or image.** kwemu interprets it and
  translates its hot code to WebAssembly (`--no-jit` turns that off).
- **A native WebAssembly program** (`wasm32-wasip1`, or raw Linux system calls
  through `jerboa.syscall`). Its calls go straight into the kernel.
  `wasm/program.sh PATH/Cargo.toml` builds a Rust one.

## Speed

`user/cpubench`, median ms, Apple M5, Node 24.23, 2026-12-27. "Hardware" is the
native kernel under HVF. All three compute the same checksums.

| | hardware | native wasm | translated ARM64 |
|---|---|---|---|
| integer loop | 57.3 | 56.7 | 67.1 |
| calls (fib) | 4.75 | 9.87 | 27.4 |
| sha256 | 6.71 | 5.99 | 18.2 |
| sieve | 6.98 | 3.86 | 8.85 |
| pointer chase | 99.6 | 84.5 | 97 |
| matrix product | 3.79 | 3.80 | 52.5 |
| sort | 4.20 | 4.38 | 21.0 |
| bytecode interpreter | 10.8 | 12.4 | 49.8 (*) |
| memcpy | 33.3 | 23.2 | 154 |

(*) By itself. After the others in the same machine, 217 in some runs.

What stays slower, and why: V8 checks the stack at every call and loop, and
translated code looks up a software TLB at every memory access, because
WebAssembly has no page tables.

## Limits

- Native programs: one thread, one program per machine, no fork, no signal
  handlers.
- Translated floating point gives the hardware's bits and flags
  (`user/fpcheck`).
- The translator's cache takes 24 MiB of the host per machine, on top of `--mem`.
- One CPU. The suite skips what this host lacks: folders of the host
  (virtio-9p), a balloon, faulty devices, a record of the disk's writes, and
  a clock the vDSO can read.
- Everything in this repository is Apache-2.0, but **the built module links
  kwemu, which is GPL-2.0-or-later**: who gives the module to others does it
  under the GPL, version 3 or later (version 2 does not go with Apache-2.0),
  with the sources of both. No release has it.
