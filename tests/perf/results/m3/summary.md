# ABI benchmark summary: m3

- runs: 3 (medians shown)
- kernel-calibrated TSC: 7544000000 Hz (7.544 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 37.1 | 16465.3 | 444.382 | 5.2 | 2182.6 |
| getppid round-trip | 97.8 | 37215.2 | 380.339 | 13.8 | 4933.1 |
| open+close /tmp/abibench.tmp | 312762.2 | 318413.8 | 1.018 | 41458.4 | 44815.4 |
| write 1 byte to open /tmp file | 100688.6 | 63210.9 | 0.628 | 14171.5 | 8896.7 |
| write 64 bytes to open /tmp file | 96823.3 | 81232.0 | 0.839 | 13627.5 | 11433.1 |
| read 1 byte from open /tmp file | 41348.1 | 8881.7 | 0.215 | 5135.8 | 1103.2 |
| anonymous mmap 4 KiB (syscall only) | 218519.6 | 5391490.3 | 24.673 | 28966.0 | 758830.4 |
| anonymous mmap 32 MiB (one call) | 3026372260.0 | 196614.0 | 0.000 | 401162812.8 | 26062.3 |
| touch one byte per page, 32 MiB | 1517.3 | 302740.0 | 199.522 | 210.2 | 42609.4 |
| sched_yield, one runnable task | 1341733.5 | 1603507.7 | 1.195 | 177854.4 | 220608.0 |
| sched_yield, two runnable tasks (100 iters) | 143997903.4 | 168500957.7 | 1.170 | 18562032.8 | 23715828.0 |
| open+close /disk/abibench.tmp (ATA-bound) | 522941.0 | 466801.6 | 0.893 | 64953.5 | 65700.4 |
| write 1 byte to open /disk file (ATA-bound) | 181867270.7 | 279874852.0 | 1.539 | 24107538.5 | 39391252.9 |
| write 64 bytes to open /disk file (ATA-bound) | 225886134.9 | 569657989.8 | 2.522 | 28056904.1 | 75511398.4 |
| read 64 bytes from /disk file (ATA-bound) | 252112.0 | 23079.2 | 0.092 | 32256.4 | 2866.6 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 54561.1 | 39138.0..77348.0 |
| futex_eagain_linuxonly | 18600.2 | 3089.8..38544.2 |
| clock_gettime_linuxonly | 18983.4 | 16681.2..25957.2 |

The `/disk` rows include FFS2 + ATA latency (one write sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The `/tmp` write rows are descriptor writes on both sides (native SYS_WRITE on an open file vs Linux write(2)); the `/disk` write rows use the native path-based SYS_WRITE_FILE, so those two are not matched.  See docs/PERFORMANCE.md for the full caveats.

