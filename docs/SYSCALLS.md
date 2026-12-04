# System calls

The Linux system calls the Jerboa kernel implements. This file is generated
from `crates/core/src/abi/syscalls.rs`, the table the kernel dispatches on:
change the table and run `cargo xtask syscalls`.

A call that is not listed returns `ENOSYS` and is logged once per call number.

- **full**: behaves as on Linux for what one application per VM can observe.
- **partial**: works for the common cases; the note says what is missing.
- **stub**: accepted and answered with a fixed result; the note says which.

32 calls: 12 full, 10 partial, 10 stubs.

| Call | x86_64 | ARM64 | Level | Note |
|---|---|---|---|---|
| `read` | 0 | 63 | partial | standard input only: always end of file |
| `write` | 1 | 64 | partial | standard output and error only, to the console |
| `writev` | 20 | 66 | partial | standard output and error only, to the console |
| `close` | 3 | 57 | partial | the three standard descriptors only |
| `ioctl` | 16 | 29 | stub | ENOTTY: no descriptor is a terminal |
| `poll` | 7 | n/a | stub | reports no events and no invalid descriptors |
| `ppoll` | 271 | 73 | stub | reports no events and no invalid descriptors |
| `readlinkat` | 267 | 78 | stub | ENOENT: no file system yet |
| `readlink` | 89 | n/a | stub | ENOENT: no file system yet |
| `brk` | 12 | 214 | full |  |
| `mmap` | 9 | 222 | partial | anonymous private mappings only |
| `munmap` | 11 | 215 | full |  |
| `mprotect` | 10 | 226 | full |  |
| `madvise` | 28 | 233 | stub | accepted, no effect |
| `exit` | 60 | 93 | full |  |
| `exit_group` | 231 | 94 | full |  |
| `getpid` | 39 | 172 | full |  |
| `gettid` | 186 | 178 | full |  |
| `getuid` | 102 | 174 | full | always 0 |
| `geteuid` | 107 | 175 | full | always 0 |
| `getgid` | 104 | 176 | full | always 0 |
| `getegid` | 108 | 177 | full | always 0 |
| `set_tid_address` | 218 | 96 | partial | the address is not cleared at thread exit yet |
| `set_robust_list` | 273 | 99 | stub | accepted, the list is not walked at exit |
| `arch_prctl` | 158 | n/a | partial | ARCH_SET_FS and ARCH_GET_FS |
| `prlimit64` | 302 | 261 | partial | reports limits; setting them has no effect |
| `rt_sigaction` | 13 | 134 | stub | accepted, handlers are never called |
| `rt_sigprocmask` | 14 | 135 | stub | accepted, the mask is not kept |
| `sigaltstack` | 131 | 132 | stub | accepted, the stack is not used |
| `clock_gettime` | 228 | 113 | partial | every clock counts from boot |
| `uname` | 63 | 160 | full |  |
| `getrandom` | 318 | 278 | partial | not yet seeded from the host's entropy device |
