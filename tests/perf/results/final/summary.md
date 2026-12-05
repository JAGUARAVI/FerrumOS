# ABI benchmark summary: final

- runs: 3 (medians shown)
- kernel-calibrated TSC: 2559000000 Hz (2.559 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 88.4 | 10612.9 | 120.075 | 34.5 | 4147.3 |
| getppid round-trip | 60.2 | 24793.4 | 411.519 | 24.1 | 8883.4 |
| open+close /tmp/abibench.tmp | 188213.6 | 267596.5 | 1.422 | 75225.3 | 95878.4 |
| write 1 byte to open /tmp file | 58637.6 | 62031.2 | 1.058 | 23436.3 | 22225.4 |
| write 64 bytes to open /tmp file | 86228.4 | 78015.9 | 0.905 | 34463.8 | 27952.7 |
| read 1 byte from open /tmp file | 15132.0 | 22203.5 | 1.467 | 5682.8 | 8318.7 |
| anonymous mmap 4 KiB (syscall only) | 178747.9 | 3055835.5 | 17.096 | 71442.0 | 1194152.2 |
| anonymous mmap 32 MiB (one call) | 1626718360.0 | 972406.0 | 0.001 | 650167210.2 | 379994.5 |
| touch one byte per page, 32 MiB | 2467.7 | 192710.1 | 78.093 | 964.3 | 75508.4 |
| sched_yield, one runnable task | 1167260.9 | 1114344.5 | 0.955 | 456139.5 | 425851.0 |
| sched_yield, two runnable tasks (100 iters) | 32988958.0 | 33687201.4 | 1.021 | 11919960.8 | 13031864.7 |
| open+close /disk/abibench.tmp (ATA-bound) | 297538.0 | 349862.9 | 1.176 | 118920.1 | 136817.2 |
| write 1 byte to open /disk file (ATA-bound) | 53898909.1 | 74034608.6 | 1.374 | 20854984.5 | 29060586.8 |
| write 64 bytes to open /disk file (ATA-bound) | 55009105.2 | 132895627.6 | 2.416 | 20643608.3 | 47615774.9 |
| read 64 bytes from /disk file (ATA-bound) | 180082.7 | 52064.7 | 0.289 | 70372.3 | 18654.5 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 26642.2 | 21243.1..30022.2 |
| futex_eagain_linuxonly | 15758.6 | 15202.0..15836.6 |
| clock_gettime_linuxonly | 16785.5 | 12635.0..19473.6 |

The `/disk` rows include FFS2 + ATA latency (one write sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The `/tmp` write rows are descriptor writes on both sides (native SYS_WRITE on an open file vs Linux write(2)); the `/disk` write rows use the native path-based SYS_WRITE_FILE, so those two are not matched.  See docs/PERFORMANCE.md for the full caveats.

