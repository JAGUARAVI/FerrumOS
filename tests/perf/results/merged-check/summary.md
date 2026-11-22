# ABI benchmark summary: merged-check

- runs: 1 (medians shown)
- kernel-calibrated TSC: 2514000000 Hz (2.514 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 31.2 | 1772.7 | 56.898 | 12.4 | 705.1 |
| getppid round-trip | 32.6 | 1732.7 | 53.224 | 12.9 | 689.2 |
| open+close /tmp/abibench.tmp | 40641.7 | 29756.6 | 0.732 | 16166.1 | 11836.4 |
| write 1 byte to open /tmp file | 25060.0 | 273137.9 | 10.899 | 9968.2 | 108646.7 |
| write 64 bytes to open /tmp file | 28393.8 | 15497486.1 | 545.805 | 11294.3 | 6164473.4 |
| read 1 byte from open /tmp file | 6051.5 | 10557.5 | 1.745 | 2407.1 | 4199.5 |
| anonymous mmap 4 KiB (syscall only) | 67349.4 | 77782.6 | 1.155 | 26789.7 | 30939.8 |
| anonymous mmap 32 MiB (one call) | 586355966.0 | 361730468.0 | 0.617 | 233236263.3 | 143886423.2 |
| touch one byte per page, 32 MiB | 1576.2 | 1046.2 | 0.664 | 627.0 | 416.2 |
| sched_yield, one runnable task | 190193.2 | 197257.1 | 1.037 | 75653.6 | 78463.5 |
| sched_yield, two runnable tasks (100 iters) | 25006170.5 | 25034028.0 | 1.001 | 9946766.3 | 9957847.2 |
| open+close /disk/abibench.tmp (ATA-bound) | 24334592.5 | 29234386.9 | 1.201 | 9679631.0 | 11628634.4 |
| write 1 byte to open /disk file (ATA-bound) | 129911224.0 | 138082693.7 | 1.063 | 51675109.0 | 54925494.7 |
| write 64 bytes to open /disk file (ATA-bound) | 216436816.9 | 180384904.2 | 0.833 | 86092608.2 | 71752149.6 |
| read 64 bytes from /disk file (ATA-bound) | 23413695.5 | 8505180.5 | 0.363 | 9313323.6 | 3383126.7 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 5489.9 | 5489.9..5489.9 |
| futex_eagain_linuxonly | 5800.8 | 5800.8..5800.8 |
| clock_gettime_linuxonly | 6251.6 | 6251.6..6251.6 |

The `/disk` rows include FerrumFS + ATA PIO latency (one write_file sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The native write is path-based SYS_WRITE_FILE because the native ABI has no fd write for regular files, so write rows compare different APIs.  See docs/ABI_PERFORMANCE.md for the full caveats.

