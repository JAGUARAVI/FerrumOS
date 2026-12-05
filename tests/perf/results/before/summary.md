# ABI benchmark summary: before

- runs: 3 (medians shown)
- kernel-calibrated TSC: 2861000000 Hz (2.861 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 69.4 | 13555.8 | 195.264 | 27.8 | 4952.8 |
| getppid round-trip | 110.3 | 28294.0 | 256.500 | 38.6 | 10040.1 |
| open+close /tmp/abibench.tmp | 397919.4 | 341856.0 | 0.859 | 141690.3 | 119910.0 |
| write 1 byte to open /tmp file | 340677.4 | 87663.4 | 0.257 | 131532.3 | 33540.7 |
| write 64 bytes to open /tmp file | 309314.0 | 104979.6 | 0.339 | 108113.9 | 42092.9 |
| read 1 byte from open /tmp file | 29377.3 | 27114.5 | 0.923 | 10733.4 | 10109.1 |
| anonymous mmap 4 KiB (syscall only) | 264723.3 | 4349569.6 | 16.431 | 96720.3 | 1714529.4 |
| anonymous mmap 32 MiB (one call) | 1828580166.0 | 297750.0 | 0.000 | 668096516.6 | 104072.0 |
| touch one byte per page, 32 MiB | 5465.9 | 246226.5 | 45.048 | 2191.6 | 89962.2 |
| sched_yield, one runnable task | 1254947.0 | 1254828.3 | 1.000 | 503186.4 | 464599.7 |
| sched_yield, two runnable tasks (100 iters) | 37045620.6 | 36265152.5 | 0.979 | 14307861.2 | 13249964.4 |
| open+close /disk/abibench.tmp (ATA-bound) | 513809.3 | 502779.2 | 0.979 | 204360.3 | 183697.2 |
| write 1 byte to open /disk file (ATA-bound) | 78550343.9 | 107424987.7 | 1.368 | 28516661.4 | 39249173.5 |
| write 64 bytes to open /disk file (ATA-bound) | 64793386.3 | 152538901.7 | 2.354 | 24510960.8 | 53988559.3 |
| read 64 bytes from /disk file (ATA-bound) | 212643.4 | 75574.8 | 0.355 | 85262.0 | 27612.3 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 31919.5 | 27586.5..42025.4 |
| futex_eagain_linuxonly | 19681.3 | 15604.8..31352.0 |
| clock_gettime_linuxonly | 19616.1 | 18291.6..27184.4 |

The `/disk` rows include FFS2 + ATA PIO latency (one write_file sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The native write is path-based SYS_WRITE_FILE because the native ABI has no fd write for regular files, so write rows compare different APIs.  See docs/PERFORMANCE.md for the full caveats.

