# ABI benchmark summary: after2

- runs: 3 (medians shown)
- kernel-calibrated TSC: 4292000000 Hz (4.292 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 374.0 | 12995.4 | 34.748 | 87.1 | 3997.4 |
| getppid round-trip | 117.2 | 28104.5 | 239.807 | 43.6 | 8644.9 |
| open+close /tmp/abibench.tmp | 309878.6 | 283356.1 | 0.914 | 90156.7 | 90897.8 |
| write 1 byte to open /tmp file | 58777.7 | 74360.4 | 1.265 | 16953.9 | 20064.2 |
| write 64 bytes to open /tmp file | 78519.1 | 85523.4 | 1.089 | 24152.3 | 26306.8 |
| read 1 byte from open /tmp file | 17402.9 | 25392.5 | 1.459 | 5353.1 | 7067.4 |
| anonymous mmap 4 KiB (syscall only) | 284245.5 | 4327533.5 | 15.225 | 71135.3 | 1331139.2 |
| anonymous mmap 32 MiB (one call) | 1917522558.0 | 209560.0 | 0.000 | 589825456.2 | 64460.2 |
| touch one byte per page, 32 MiB | 5303.1 | 265156.4 | 50.001 | 1854.5 | 94408.3 |
| sched_yield, one runnable task | 1436451.7 | 1373312.3 | 0.956 | 407071.2 | 394938.5 |
| sched_yield, two runnable tasks (100 iters) | 43377221.3 | 46183738.5 | 1.065 | 15112406.5 | 14687549.6 |
| open+close /disk/abibench.tmp (ATA-bound) | 418194.3 | 411220.5 | 0.983 | 117221.7 | 113268.3 |
| write 1 byte to open /disk file (ATA-bound) | 74632592.4 | 90837533.2 | 1.217 | 22956810.9 | 27941412.9 |
| write 64 bytes to open /disk file (ATA-bound) | 72332309.9 | 153578274.7 | 2.123 | 20086416.2 | 49934575.2 |
| read 64 bytes from /disk file (ATA-bound) | 217859.5 | 63804.6 | 0.293 | 75472.3 | 19201.0 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 29302.5 | 26178.9..31666.4 |
| futex_eagain_linuxonly | 15949.3 | 15430.9..17547.9 |
| clock_gettime_linuxonly | 16556.6 | 14795.9..17766.9 |

The `/disk` rows include FFS2 + ATA latency (one write sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The `/tmp` write rows are descriptor writes on both sides (native SYS_WRITE on an open file vs Linux write(2)); the `/disk` write rows use the native path-based SYS_WRITE_FILE, so those two are not matched.  See docs/PERFORMANCE.md for the full caveats.

