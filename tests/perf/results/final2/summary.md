# ABI benchmark summary: final2

- runs: 3 (medians shown)
- kernel-calibrated TSC: 52633000000 Hz (52.633 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 97.1 | 26129.8 | 269.141 | 3.7 | 869.1 |
| getppid round-trip | 31.9 | 51941.4 | 1629.737 | 1.9 | 1149.8 |
| open+close /tmp/abibench.tmp | 705378.1 | 694910.8 | 0.985 | 21472.7 | 24626.5 |
| write 1 byte to open /tmp file | 60718.3 | 156412.6 | 2.576 | 1962.3 | 3738.5 |
| write 64 bytes to open /tmp file | 80144.6 | 124890.6 | 1.558 | 3001.4 | 3577.6 |
| read 1 byte from open /tmp file | 85217.1 | 7184.2 | 0.084 | 1619.1 | 640.5 |
| anonymous mmap 4 KiB (syscall only) | 239112.3 | 7019930.8 | 29.358 | 21317.0 | 292000.1 |
| anonymous mmap 32 MiB (one call) | 3639717524.0 | 232056.0 | 0.000 | 87629484.2 | 5218.2 |
| touch one byte per page, 32 MiB | 4574.4 | 587414.6 | 128.415 | 139.7 | 18950.2 |
| sched_yield, one runnable task | 1714435.1 | 1858932.2 | 1.084 | 50022.5 | 56588.5 |
| sched_yield, two runnable tasks (100 iters) | 246190626.7 | 324130292.3 | 1.317 | 13251778.0 | 7284370.9 |
| open+close /disk/abibench.tmp (ATA-bound) | 393981.3 | 518113.6 | 1.315 | 13220.7 | 27394.3 |
| write 1 byte to open /disk file (ATA-bound) | 506374461.7 | 455952203.3 | 0.900 | 17217379.7 | 24892843.1 |
| write 64 bytes to open /disk file (ATA-bound) | 507495477.6 | 699860694.4 | 1.379 | 20596959.9 | 34125054.5 |
| read 64 bytes from /disk file (ATA-bound) | 639704.9 | 165326.5 | 0.258 | 39051.0 | 7133.3 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 40654.9 | 23556.3..60353.0 |
| futex_eagain_linuxonly | 20750.1 | 2723.0..38591.7 |
| clock_gettime_linuxonly | 21484.5 | 18233.5..40157.7 |

The `/disk` rows include FFS2 + ATA latency (one write sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The `/tmp` write rows are descriptor writes on both sides (native SYS_WRITE on an open file vs Linux write(2)); the `/disk` write rows use the native path-based SYS_WRITE_FILE, so those two are not matched.  See docs/PERFORMANCE.md for the full caveats.

