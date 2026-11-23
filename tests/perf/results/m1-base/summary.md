# ABI benchmark summary: m1-base

- runs: 2 (medians shown)
- kernel-calibrated TSC: 8431000000 Hz (8.431 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 54.6 | 8076.0 | 147.938 | 4.9 | 714.1 |
| getppid round-trip | 694.6 | 5997.6 | 8.634 | 30.7 | 413.7 |
| open+close /tmp/abibench.tmp | 318835.9 | 140513.2 | 0.441 | 28440.3 | 13013.0 |
| write 1 byte to open /tmp file | 199576.7 | 44107.2 | 0.221 | 17523.0 | 3577.9 |
| write 64 bytes to open /tmp file | 192253.7 | 55811.6 | 0.290 | 15144.2 | 4536.4 |
| read 1 byte from open /tmp file | 6845.2 | 7039.2 | 1.028 | 532.8 | 570.8 |
| anonymous mmap 4 KiB (syscall only) | 194518.9 | 540261.9 | 2.777 | 15659.3 | 42321.3 |
| anonymous mmap 32 MiB (one call) | 1181172582.0 | 437949.0 | 0.000 | 87491209.2 | 40632.1 |
| touch one byte per page, 32 MiB | 1229.6 | 195134.7 | 158.692 | 94.8 | 14853.4 |
| sched_yield, one runnable task | 575689.3 | 568281.7 | 0.987 | 50969.6 | 49905.1 |
| sched_yield, two runnable tasks (100 iters) | 185745259.0 | 208878972.6 | 1.125 | 16337676.2 | 18898586.0 |
| open+close /disk/abibench.tmp (ATA-bound) | 414337953.2 | 332895151.5 | 0.803 | 35017901.5 | 27197600.9 |
| write 1 byte to open /disk file (ATA-bound) | 3852717013.1 | 3183744690.5 | 0.826 | 320407593.9 | 249287046.7 |
| write 64 bytes to open /disk file (ATA-bound) | 3440938149.8 | 4420013699.9 | 1.285 | 294637509.1 | 331521847.4 |
| read 64 bytes from /disk file (ATA-bound) | 247270483.2 | 204265716.0 | 0.826 | 22821094.0 | 16792537.1 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 4985.6 | 4851.9..5119.4 |
| futex_eagain_linuxonly | 16355.7 | 16280.2..16431.2 |
| clock_gettime_linuxonly | 3658.8 | 3583.7..3733.8 |

The `/disk` rows include FerrumFS + ATA PIO latency (one write_file sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The native write is path-based SYS_WRITE_FILE because the native ABI has no fd write for regular files, so write rows compare different APIs.  See docs/ABI_PERFORMANCE.md for the full caveats.

