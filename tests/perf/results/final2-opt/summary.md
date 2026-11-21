# ABI benchmark summary: final optimized kernel (10 paired boots, required disk counts)

- runs: 10 (medians shown)
- kernel-calibrated TSC: 2511000000 Hz (2.511 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 3457.6 | 652.2 | 0.189 | 1393.7 | 259.8 |
| getppid round-trip | 3235.4 | 669.6 | 0.207 | 1295.2 | 266.7 |
| open+close /tmp/abibench.tmp | 21912.6 | 5834.0 | 0.266 | 8774.6 | 2338.6 |
| write 1 byte to open /tmp file | 36772.1 | 2025.1 | 0.055 | 14767.9 | 814.4 |
| write 64 bytes to open /tmp file | 39028.7 | 4213.5 | 0.108 | 15643.3 | 1688.9 |
| read 1 byte from open /tmp file | 8938.2 | 1712.5 | 0.192 | 3595.4 | 687.5 |
| anonymous mmap 4 KiB (syscall only) | 36837.9 | 32569.2 | 0.884 | 14765.7 | 13012.0 |
| anonymous mmap 32 MiB (one call) | 290061426.0 | 252475280.0 | 0.870 | 114554551.6 | 101214473.0 |
| touch one byte per page, 32 MiB | 961.3 | 940.2 | 0.978 | 384.8 | 376.8 |
| sched_yield, one runnable task | 2554.9 | 845.8 | 0.331 | 1022.4 | 338.3 |
| sched_yield, two runnable tasks (100 iters) | 25059791.9 | 25109089.4 | 1.002 | 10028182.7 | 10093488.3 |
| open+close /disk/abibench.tmp (ATA-bound) | 6656808.8 | 6314641.3 | 0.949 | 2677579.1 | 2549284.6 |
| write 1 byte to open /disk file (ATA-bound) | 42661355.7 | 37280045.8 | 0.874 | 17081774.1 | 14894210.3 |
| write 64 bytes to open /disk file (ATA-bound) | 41104313.6 | 36356209.2 | 0.884 | 16547630.3 | 14580435.5 |
| read 64 bytes from /disk file (ATA-bound) | 4846931.3 | 4334436.2 | 0.894 | 1939759.5 | 1732916.8 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 1459.8 | 1365.8..2742.8 |
| futex_eagain_linuxonly | 1169.4 | 1092.2..2034.3 |
| clock_gettime_linuxonly | 975.4 | 837.0..1746.5 |
| mmap64_linuxonly | 553830212.0 | 509996286.0..985967308.0 |
| touch64_linuxonly | 923.3 | 894.9..1500.1 |

The `/disk` rows include FerrumFS + ATA PIO latency (one write_file sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The native write is path-based SYS_WRITE_FILE because the native ABI has no fd write for regular files, so write rows compare different APIs.  See docs/ABI_PERFORMANCE.md for the full caveats.

