# System calls

The Linux system calls the Jerboa kernel implements. This file is generated
from `crates/core/src/abi/syscalls.rs`, the table the kernel dispatches on:
change the table and run `cargo xtask syscalls`.

A call that is not listed returns `ENOSYS` and is logged once per call number.

- **full**: behaves as on Linux for what one application per VM can observe.
- **partial**: works for the common cases; the note says what is missing.
- **stub**: accepted and answered with a fixed result; the note says which.

226 calls: 126 full, 88 partial, 12 stubs.

| Call | x86_64 | ARM64 | Level | Note |
|---|---|---|---|---|
| `read` | 0 | 63 | full |  |
| `write` | 1 | 64 | full |  |
| `readv` | 19 | 65 | full |  |
| `writev` | 20 | 66 | full |  |
| `pread64` | 17 | 67 | full |  |
| `preadv` | 295 | 69 | full |  |
| `pwrite64` | 18 | 68 | full |  |
| `pwritev` | 296 | 70 | full |  |
| `sendfile` | 40 | 71 | partial | the file read from must have positions, as before Linux 5.12 |
| `lseek` | 8 | 62 | partial | SEEK_DATA and SEEK_HOLE report no holes |
| `close` | 3 | 57 | full |  |
| `close_range` | 436 | 436 | partial | CLOSE_RANGE_UNSHARE is refused |
| `dup` | 32 | 23 | full |  |
| `dup2` | 33 | n/a | full |  |
| `dup3` | 292 | 24 | full |  |
| `fcntl` | 72 | 25 | partial | descriptor and status flags, duplication and record locks; a wait for a lock that can never come is not found out (no EDEADLK); no signals on readiness: O_ASYNC is refused |
| `ioctl` | 16 | 29 | partial | FIONBIO, FIOCLEX and FIONCLEX; ENOTTY otherwise: no descriptor is a terminal |
| `pipe` | 22 | n/a | full |  |
| `pipe2` | 293 | 59 | partial | O_DIRECT (packet mode) is refused |
| `eventfd` | 284 | n/a | full |  |
| `signalfd` | 282 | n/a | full |  |
| `signalfd4` | 289 | 74 | full |  |
| `eventfd2` | 290 | 19 | full |  |
| `inotify_init` | 253 | n/a | full |  |
| `inotify_init1` | 294 | 26 | full |  |
| `inotify_add_watch` | 254 | 27 | partial | on a volume; a watch in a folder of the host is made and tells nothing |
| `inotify_rm_watch` | 255 | 28 | full |  |
| `open` | 2 | n/a | partial | FIFOs, sockets and device nodes on disk cannot be opened; O_TMPFILE is not offered, nor O_PATH of a symlink itself; O_DIRECT writes are durable, as with O_DSYNC, and need no alignment |
| `openat` | 257 | 56 | partial | as open |
| `creat` | 85 | n/a | full |  |
| `stat` | 4 | n/a | full |  |
| `lstat` | 6 | n/a | full |  |
| `fstat` | 5 | 80 | full |  |
| `newfstatat` | 262 | 79 | full |  |
| `statx` | 332 | 291 | partial | the fields of stat; no birth time, attributes or mount id |
| `setxattr` | 188 | 5 | partial | no file system here keeps extended attributes: reading, setting or removing one is EOPNOTSUPP, after the file is found |
| `lsetxattr` | 189 | 6 | partial | as setxattr |
| `fsetxattr` | 190 | 7 | partial | as setxattr |
| `getxattr` | 191 | 8 | partial | as setxattr |
| `lgetxattr` | 192 | 9 | partial | as setxattr |
| `fgetxattr` | 193 | 10 | partial | as setxattr |
| `listxattr` | 194 | 11 | full |  |
| `llistxattr` | 195 | 12 | full |  |
| `flistxattr` | 196 | 13 | full |  |
| `removexattr` | 197 | 14 | partial | as setxattr |
| `lremovexattr` | 198 | 15 | partial | as setxattr |
| `fremovexattr` | 199 | 16 | partial | as setxattr |
| `access` | 21 | n/a | partial | the program runs as root: only the execute bit and a read-only disk are checked |
| `faccessat` | 269 | 48 | partial | as access |
| `faccessat2` | 439 | 439 | partial | as access |
| `readlinkat` | 267 | 78 | full |  |
| `readlink` | 89 | n/a | full |  |
| `getcwd` | 79 | 17 | full |  |
| `chdir` | 80 | 49 | full |  |
| `fchdir` | 81 | 50 | full |  |
| `mkdir` | 83 | n/a | full |  |
| `mkdirat` | 258 | 34 | full |  |
| `rmdir` | 84 | n/a | full |  |
| `unlink` | 87 | n/a | full |  |
| `unlinkat` | 263 | 35 | full |  |
| `rename` | 82 | n/a | full |  |
| `renameat` | 264 | 38 | full |  |
| `renameat2` | 316 | 276 | partial | RENAME_NOREPLACE; RENAME_EXCHANGE and RENAME_WHITEOUT are EINVAL |
| `link` | 86 | n/a | full |  |
| `linkat` | 265 | 37 | partial | AT_EMPTY_PATH is refused |
| `symlink` | 88 | n/a | full |  |
| `symlinkat` | 266 | 36 | full |  |
| `chmod` | 90 | n/a | full |  |
| `fchmod` | 91 | 52 | full |  |
| `fchmodat` | 268 | 53 | full |  |
| `chown` | 92 | n/a | full |  |
| `lchown` | 94 | n/a | full |  |
| `fchown` | 93 | 55 | full |  |
| `fchownat` | 260 | 54 | full |  |
| `utimensat` | 280 | 88 | full |  |
| `truncate` | 76 | 45 | full |  |
| `ftruncate` | 77 | 46 | full |  |
| `fallocate` | 285 | 47 | partial | mode 0 only; the space is set aside until the machine ends, as the disk is not told; not in a folder of the host |
| `fsync` | 74 | 82 | full |  |
| `fdatasync` | 75 | 83 | full |  |
| `sync` | 162 | 81 | full |  |
| `syncfs` | 306 | 267 | full |  |
| `getdents64` | 217 | 61 | full |  |
| `statfs` | 137 | 43 | full |  |
| `fstatfs` | 138 | 44 | partial | only for a file of a volume or of a folder of the host |
| `flock` | 73 | 32 | partial | in a folder of the host the locks are the machine's own: the host does not see them |
| `sync_file_range` | 277 | 84 | partial | with both waits it is fdatasync of the whole file; without, the kernel writes out when it would anyway |
| `fadvise64` | 221 | 223 | stub | succeeds and changes nothing |
| `readahead` | 187 | 213 | stub | succeeds and changes nothing |
| `umask` | 95 | 166 | full |  |
| `poll` | 7 | n/a | full |  |
| `ppoll` | 271 | 73 | full |  |
| `select` | 23 | n/a | full |  |
| `pselect6` | 270 | 72 | full |  |
| `epoll_create` | 213 | n/a | full |  |
| `epoll_create1` | 291 | 20 | full |  |
| `epoll_ctl` | 233 | 21 | partial | EPOLLEXCLUSIVE is accepted and wakes every waiter |
| `epoll_wait` | 232 | n/a | full |  |
| `epoll_pwait` | 281 | 22 | full |  |
| `epoll_pwait2` | 441 | 441 | full |  |
| `timerfd_create` | 283 | 85 | partial | CLOCK_REALTIME and CLOCK_MONOTONIC (and their aliases) |
| `timerfd_settime` | 286 | 86 | partial | TFD_TIMER_CANCEL_ON_SET has no effect: the wall clock is never stepped |
| `timerfd_gettime` | 287 | 87 | full |  |
| `socket` | 41 | 198 | partial | TCP and UDP over IPv4; an AF_INET6 socket takes the IPv4 addresses written as IPv6 (::, ::1, ::ffff:a.b.c.d) and no other; Unix sockets of the three kinds; route netlink, which answers what interfaces, addresses and routes the machine has and changes none; no raw sockets |
| `socketpair` | 53 | 199 | partial | AF_UNIX |
| `bind` | 49 | 200 | partial | one UDP socket per port; a TCP port somebody listens on is taken whatever SO_REUSEADDR says |
| `listen` | 50 | 201 | full |  |
| `accept` | 43 | 202 | full |  |
| `accept4` | 288 | 242 | full |  |
| `connect` | 42 | 203 | full |  |
| `getsockname` | 51 | 204 | full |  |
| `getpeername` | 52 | 205 | full |  |
| `sendto` | 44 | 206 | partial | MSG_DONTWAIT and MSG_NOSIGNAL; MSG_OOB is refused, and MSG_MORE on a datagram; on a stream MSG_MORE and MSG_ZEROCOPY are hints; a datagram larger than the MTU is refused, not fragmented |
| `recvfrom` | 45 | 207 | partial | MSG_PEEK, MSG_DONTWAIT, MSG_WAITALL and MSG_TRUNC; the queue of errors (MSG_ERRQUEUE) is always empty; no out-of-band data |
| `sendmsg` | 46 | 211 | partial | as sendto; of ancillary data, IP_PKTINFO, IP_TTL, IP_TOS and IPV6_PKTINFO on a datagram, others of IP refused; refused on a Unix socket: descriptors and credentials are not passed |
| `recvmsg` | 47 | 212 | partial | as recvfrom; of ancillary data, what IP_PKTINFO, IP_RECVTTL, IP_RECVTOS and IPV6_RECVPKTINFO ask for |
| `sendmmsg` | 307 | 269 | partial | as sendmsg |
| `recvmmsg` | 299 | 243 | partial | as recvmsg; as on Linux, the timeout is looked at when a message has come |
| `shutdown` | 48 | 210 | full |  |
| `setsockopt` | 54 | 208 | partial | SO_REUSEADDR, SO_KEEPALIVE, SO_SNDBUF, SO_RCVBUF, SO_LINGER (a close does not wait), SO_RCVTIMEO, SO_SNDTIMEO, SO_BROADCAST, TCP_NODELAY, TCP_CORK, TCP_MAXSEG, TCP_SYNCNT, TCP_USER_TIMEOUT, the TCP_KEEP* options, IP_TTL, IP_TOS and those recvmsg answers to act; hints (TCP_QUICKACK, TCP_FASTOPEN, IP_MTU_DISCOVER...) are kept and told back; the rest is ENOPROTOOPT, and joining a multicast group ENODEV |
| `getsockopt` | 55 | 209 | partial | the options setsockopt takes, SO_ERROR, SO_TYPE, SO_DOMAIN, SO_PROTOCOL, SO_ACCEPTCONN, IP_MTU and TCP_INFO (state, RTT, RTO, MSS, cwnd and retransmissions; the rest 0) |
| `brk` | 12 | 214 | full |  |
| `mmap` | 9 | 222 | partial | anonymous memory, files and memory files (/dev/shm, memfd); shared anonymous memory is shared with the copies fork makes; of a file in a folder of the host, a private copy made at the call, and MAP_SHARED is ENODEV; MAP_HUGETLB finds no huge pages, MAP_SYNC is refused and MAP_GROWSDOWN does not grow |
| `munmap` | 11 | 215 | full |  |
| `memfd_create` | 319 | 279 | partial | no seals |
| `shmget` | 29 | 194 | partial | permissions are kept and not checked: every process is the same user |
| `shmat` | 30 | 196 | full |  |
| `shmdt` | 67 | 197 | full |  |
| `shmctl` | 31 | 195 | partial | IPC_STAT, IPC_SET (the mode) and IPC_RMID |
| `mprotect` | 10 | 226 | full |  |
| `mremap` | 25 | 216 | partial | anonymous memory and files; MREMAP_DONTUNMAP is refused |
| `madvise` | 28 | 233 | partial | MADV_DONTNEED, MADV_REMOVE (not of a file on a disk), MADV_DONTFORK, MADV_WIPEONFORK and their opposites act; MADV_FREE is refused; hints about reading ahead, huge pages and dumps are accepted without effect |
| `mincore` | 27 | 232 | partial | reports every mapped page as resident |
| `mlock` | 149 | 228 | stub | accepted: memory is never swapped |
| `munlock` | 150 | 229 | stub | accepted: memory is never swapped |
| `mlockall` | 151 | 230 | stub | accepted: memory is never swapped |
| `munlockall` | 152 | 231 | stub | accepted: memory is never swapped |
| `msync` | 26 | 227 | partial | MS_SYNC writes the whole of each file mapped shared in the range; MS_INVALIDATE has no effect |
| `membarrier` | 324 | 283 | partial | MEMBARRIER_CMD_QUERY reports no commands |
| `exit` | 60 | 93 | full |  |
| `exit_group` | 231 | 94 | full |  |
| `clone` | 56 | 220 | partial | threads (CLONE_VM with CLONE_THREAD and CLONE_SIGHAND), and with the fork capability a copy of the process (none of the three); no vfork, no namespaces |
| `fork` | 57 | n/a | partial | ENOSYS without the fork capability |
| `wait4` | 61 | 260 | partial | children that ended; none is ever reported stopped or continued |
| `waitid` | 247 | 95 | partial | P_ALL, P_PID, P_PGID and P_PIDFD with WEXITED |
| `pidfd_open` | 434 | 434 | partial | readable once the process ends, but an epoll on it is not woken by the end |
| `pidfd_send_signal` | 424 | 424 | partial | no siginfo of the caller's |
| `clone3` | 435 | 435 | stub | ENOSYS: C libraries fall back to clone |
| `futex` | 202 | 98 | partial | WAIT, WAKE, REQUEUE, CMP_REQUEUE, WAIT_BITSET and WAKE_BITSET, in a process and across processes on shared memory; no priority inheritance, no WAKE_OP |
| `set_tid_address` | 218 | 96 | full |  |
| `set_robust_list` | 273 | 99 | partial | locks of a dying thread are released with FUTEX_OWNER_DIED; priority-inheriting locks are not woken |
| `get_robust_list` | 274 | 100 | partial | the calling thread only |
| `rseq` | 334 | 293 | stub | ENOSYS: restartable sequences are optional |
| `get_mempolicy` | 239 | 236 | stub | ENOSYS: one NUMA node, as Linux built without NUMA |
| `getpid` | 39 | 172 | full |  |
| `getppid` | 110 | 173 | full | 0 for the application: it has no parent |
| `gettid` | 186 | 178 | full |  |
| `getuid` | 102 | 174 | full |  |
| `geteuid` | 107 | 175 | full |  |
| `getgid` | 104 | 176 | full |  |
| `getegid` | 108 | 177 | full |  |
| `getresuid` | 118 | 148 | full |  |
| `getresgid` | 120 | 150 | full |  |
| `setuid` | 105 | 146 | partial | who the process is told it is and who owns the files it makes; access is not checked against it |
| `setgid` | 106 | 144 | partial | as setuid |
| `setreuid` | 113 | 145 | partial | as setuid |
| `setregid` | 114 | 143 | partial | as setuid |
| `setresuid` | 117 | 147 | partial | as setuid |
| `setresgid` | 119 | 149 | partial | as setuid |
| `setfsuid` | 122 | 151 | stub | reports the effective user and changes nothing |
| `setfsgid` | 123 | 152 | stub | reports the effective group and changes nothing |
| `setgroups` | 116 | 159 | full |  |
| `getpgid` | 121 | 155 | full |  |
| `getpgrp` | 111 | n/a | full |  |
| `getsid` | 124 | 156 | full |  |
| `setsid` | 112 | 157 | full |  |
| `setpgid` | 109 | 154 | full |  |
| `getgroups` | 115 | 158 | full |  |
| `arch_prctl` | 158 | n/a | partial | ARCH_SET_FS and ARCH_GET_FS |
| `prctl` | 157 | 167 | partial | PR_SET_NAME, PR_GET_NAME, PR_SET_PDEATHSIG, PR_GET_DUMPABLE, PR_SET_DUMPABLE, PR_SET_NO_NEW_PRIVS, PR_GET_NO_NEW_PRIVS |
| `prlimit64` | 302 | 261 | partial | of the calling process; RLIMIT_NOFILE is kept to, the others are kept and told back, without effect |
| `getrlimit` | 97 | 163 | partial | as prlimit64 |
| `setrlimit` | 160 | 164 | partial | as prlimit64 |
| `sched_yield` | 24 | 124 | full |  |
| `sched_getaffinity` | 204 | 123 | partial | every thread may run on every CPU |
| `sched_setaffinity` | 203 | 122 | stub | accepted without effect: threads are not pinned |
| `sched_setscheduler` | 144 | 119 | partial | the policy and priority are checked, kept per process and told back; every thread is scheduled alike |
| `sched_setparam` | 142 | 118 | partial | as sched_setscheduler |
| `sched_getscheduler` | 145 | 120 | partial | what sched_setscheduler kept, per process |
| `sched_getparam` | 143 | 121 | partial | what sched_setscheduler kept, per process |
| `sched_get_priority_max` | 146 | 125 | full |  |
| `sched_get_priority_min` | 147 | 126 | full |  |
| `getpriority` | 140 | 141 | partial | the nice value setpriority kept; a group or a user is the caller's process |
| `setpriority` | 141 | 140 | partial | the nice value is kept and told back, without effect: every thread is scheduled alike |
| `getcpu` | 309 | 168 | full |  |
| `getrusage` | 98 | 165 | partial | CPU time only |
| `times` | 100 | 153 | partial | CPU time is reported as user time |
| `sysinfo` | 99 | 179 | partial | memory, uptime and the number of threads |
| `capget` | 125 | 90 | partial | reports every capability: the application is root in its VM |
| `uname` | 63 | 160 | full |  |
| `rt_sigaction` | 13 | 134 | full |  |
| `rt_sigprocmask` | 14 | 135 | full |  |
| `rt_sigreturn` | 15 | 139 | full |  |
| `rt_sigpending` | 127 | 136 | full |  |
| `rt_sigsuspend` | 130 | 133 | full |  |
| `rt_sigtimedwait` | 128 | 137 | full |  |
| `sigaltstack` | 131 | 132 | full |  |
| `kill` | 62 | 129 | partial | no job control: the stop signals stop nothing |
| `tkill` | 200 | 130 | full |  |
| `tgkill` | 234 | 131 | full |  |
| `pause` | 34 | n/a | full |  |
| `clock_gettime` | 228 | 113 | full |  |
| `clock_getres` | 229 | 114 | full |  |
| `clock_nanosleep` | 230 | 115 | partial | CLOCK_REALTIME, CLOCK_MONOTONIC and CLOCK_BOOTTIME |
| `nanosleep` | 35 | 101 | full |  |
| `gettimeofday` | 96 | 169 | full |  |
| `time` | 201 | n/a | full |  |
| `setitimer` | 38 | 103 | partial | ITIMER_REAL only |
| `getitimer` | 36 | 102 | partial | ITIMER_REAL only |
| `alarm` | 37 | n/a | full |  |
| `timer_create` | 222 | 107 | partial | SIGEV_SIGNAL, SIGEV_THREAD_ID and SIGEV_NONE; a CPU-time clock is looked at, never early and late by at most a look; not the CPU clocks of other processes |
| `timer_settime` | 223 | 110 | full |  |
| `timer_gettime` | 224 | 108 | full |  |
| `timer_getoverrun` | 225 | 109 | full |  |
| `timer_delete` | 226 | 111 | full |  |
| `getrandom` | 318 | 278 | partial | never blocks: if the machine gives no entropy at boot the kernel says so and goes on |
