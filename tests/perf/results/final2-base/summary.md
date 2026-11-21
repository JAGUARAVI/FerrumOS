# ABI benchmark summary: baseline kernel (10 paired boots, required disk counts)

- runs: 10 (medians shown)
- kernel-calibrated TSC: 2509000000 Hz (2.509 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 3593.7 | 454.6 | 0.127 | 1437.8 | 182.3 |
| getppid round-trip | 3467.0 | 468.8 | 0.135 | 1381.8 | 187.6 |
| open+close /tmp/abibench.tmp | 23781.8 | 8322.3 | 0.350 | 9510.8 | 3330.8 |
| write 1 byte to open /tmp file | 38238.2 | 3429.5 | 0.090 | 15303.8 | 1376.4 |
| write 64 bytes to open /tmp file | 39298.7 | 5779.8 | 0.147 | 15780.6 | 2325.9 |
| read 1 byte from open /tmp file | 8164.3 | 3150.3 | 0.386 | 3272.7 | 1269.4 |
| anonymous mmap 4 KiB (syscall only) | 37915.7 | 35879.0 | 0.946 | 15175.3 | 14358.3 |
| anonymous mmap 32 MiB (one call) | 270765072.0 | 266781010.0 | 0.985 | 108212888.6 | 107442256.0 |
| touch one byte per page, 32 MiB | 1019.7 | 943.6 | 0.925 | 408.7 | 380.1 |
| sched_yield, one runnable task | 2966.2 | 819.4 | 0.276 | 1191.0 | 329.4 |
| sched_yield, two runnable tasks (100 iters) | 25141873.2 | 25069373.6 | 0.997 | 10040816.1 | 10054997.5 |
| open+close /disk/abibench.tmp (ATA-bound) | 6623345.2 | 6290650.6 | 0.950 | 2648404.7 | 2534170.7 |
| write 1 byte to open /disk file (ATA-bound) | 44951213.8 | 41380908.9 | 0.921 | 17884717.0 | 16562724.1 |
| write 64 bytes to open /disk file (ATA-bound) | 42959026.7 | 38355157.1 | 0.893 | 17121971.6 | 15416217.4 |
| read 64 bytes from /disk file (ATA-bound) | 4477779.3 | 4915311.8 | 1.098 | 1781358.8 | 1955586.8 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 1391.7 | 1343.3..2674.0 |
| futex_eagain_linuxonly | 1101.7 | 1074.9..2187.5 |
| clock_gettime_linuxonly | 1524.6 | 1350.2..2763.1 |
| mmap64_linuxonly | 522182367.0 | 509261440.0..956864578.0 |
| touch64_linuxonly | 921.7 | 896.7..1499.3 |

The `/disk` rows include FerrumFS + ATA PIO latency (one write_file sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The native write is path-based SYS_WRITE_FILE because the native ABI has no fd write for regular files, so write rows compare different APIs.  See docs/ABI_PERFORMANCE.md for the full caveats.

