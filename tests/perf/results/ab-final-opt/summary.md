# ABI benchmark summary: final (optimized kernel)

- runs: 10 (medians shown)
- kernel-calibrated TSC: 2493000000 Hz (2.493 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 2094.8 | 453.0 | 0.216 | 847.1 | 181.9 |
| getppid round-trip | 2108.8 | 468.5 | 0.222 | 852.7 | 187.9 |
| open+close /tmp/abibench.tmp | 14973.6 | 4836.6 | 0.323 | 6054.9 | 1925.7 |
| write 1 byte to open /tmp file | 37688.5 | 1166.7 | 0.031 | 15110.9 | 464.6 |
| write 64 bytes to open /tmp file | 61700.9 | 2919.1 | 0.047 | 24865.7 | 1175.3 |
| read 1 byte from open /tmp file | 7263.9 | 1752.9 | 0.241 | 2903.4 | 697.3 |
| anonymous mmap 4 KiB (syscall only) | 35557.0 | 33476.1 | 0.941 | 14256.0 | 13433.2 |
| anonymous mmap 32 MiB (one call) | 261895731.0 | 258513494.0 | 0.987 | 104279519.5 | 103655110.8 |
| touch one byte per page, 32 MiB | 924.2 | 959.0 | 1.038 | 370.2 | 384.2 |
| sched_yield, one runnable task | 2536.0 | 824.0 | 0.325 | 1016.3 | 330.7 |
| sched_yield, two runnable tasks (100 iters) | 25040602.8 | 25051104.8 | 1.000 | 9991988.9 | 9994817.6 |
| open+close /disk/abibench.tmp (ATA-bound) | 7252055.7 | 5824731.6 | 0.803 | 2902317.8 | 2337198.2 |
| write 1 byte to open /disk file (ATA-bound) | 42075791.2 | 35079246.8 | 0.834 | 16774013.5 | 14023059.3 |
| write 64 bytes to open /disk file (ATA-bound) | 38750149.5 | 34014645.1 | 0.878 | 15528921.8 | 13554257.6 |
| read 64 bytes from /disk file (ATA-bound) | 4035825.0 | 3749626.5 | 0.929 | 1620709.1 | 1498988.4 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 1413.8 | 1323.0..2473.3 |
| futex_eagain_linuxonly | 1277.0 | 1065.6..1952.3 |
| clock_gettime_linuxonly | 1035.9 | 825.4..1546.1 |
| mmap64_linuxonly | 526601310.0 | 489609036.0..904283892.0 |
| touch64_linuxonly | 929.6 | 875.5..1361.4 |

The `/disk` rows include FerrumFS + ATA PIO latency (one write_file sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The native write is path-based SYS_WRITE_FILE because the native ABI has no fd write for regular files, so write rows compare different APIs.  See docs/ABI_PERFORMANCE.md for the full caveats.

