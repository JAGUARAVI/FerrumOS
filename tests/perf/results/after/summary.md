# ABI benchmark summary: after

- runs: 3 (medians shown)
- kernel-calibrated TSC: 3551000000 Hz (3.551 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 169.1 | 14443.5 | 85.410 | 57.8 | 4924.8 |
| getppid round-trip | 248.4 | 24827.8 | 99.950 | 70.3 | 9397.2 |
| open+close /tmp/abibench.tmp | 243753.3 | 243218.6 | 0.998 | 94771.9 | 68493.0 |
| write 1 byte to open /tmp file | 239226.8 | 44214.7 | 0.185 | 90684.9 | 17190.8 |
| write 64 bytes to open /tmp file | 280187.1 | 54437.3 | 0.194 | 90551.2 | 21165.3 |
| read 1 byte from open /tmp file | 22872.0 | 27444.5 | 1.200 | 6483.7 | 7728.7 |
| anonymous mmap 4 KiB (syscall only) | 249459.4 | 3986748.9 | 15.982 | 90716.7 | 1330044.0 |
| anonymous mmap 32 MiB (one call) | 1362694970.0 | 194276.0 | 0.000 | 516563673.2 | 75535.0 |
| touch one byte per page, 32 MiB | 5933.8 | 206162.8 | 34.744 | 2307.1 | 80156.6 |
| sched_yield, one runnable task | 1235419.0 | 1167386.4 | 0.945 | 468316.5 | 405426.3 |
| sched_yield, two runnable tasks (100 iters) | 40825741.9 | 31144697.5 | 0.763 | 15873150.0 | 11806178.0 |
| open+close /disk/abibench.tmp (ATA-bound) | 375589.6 | 278919.2 | 0.743 | 140228.0 | 108444.5 |
| write 1 byte to open /disk file (ATA-bound) | 72709343.9 | 67146639.4 | 0.923 | 23823579.7 | 21575013.2 |
| write 64 bytes to open /disk file (ATA-bound) | 66490131.1 | 132066281.9 | 1.986 | 23041739.8 | 43067930.8 |
| read 64 bytes from /disk file (ATA-bound) | 215809.9 | 77006.1 | 0.357 | 68989.7 | 29191.1 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 27453.4 | 17574.0..27562.0 |
| futex_eagain_linuxonly | 17832.3 | 9073.1..20083.4 |
| clock_gettime_linuxonly | 17209.6 | 7997.0..21132.7 |

The `/disk` rows include FFS2 + ATA PIO latency (one write_file sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The native write is path-based SYS_WRITE_FILE because the native ABI has no fd write for regular files, so write rows compare different APIs.  See docs/PERFORMANCE.md for the full caveats.

