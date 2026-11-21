# ABI benchmark summary: merged-quick

- runs: 5 (medians shown)
- kernel-calibrated TSC: 2567000000 Hz (2.567 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 3457.9 | 984.2 | 0.285 | 1408.5 | 392.8 |
| getppid round-trip | 3349.1 | 953.1 | 0.285 | 1364.2 | 376.4 |
| open+close /tmp/abibench.tmp | 22343.6 | 9725.8 | 0.435 | 9101.3 | 3881.0 |
| write 1 byte to open /tmp file | 61563.4 | 2490.0 | 0.040 | 25076.8 | 983.4 |
| write 64 bytes to open /tmp file | 64351.1 | 5119.5 | 0.080 | 26212.2 | 2021.9 |
| read 1 byte from open /tmp file | 14892.8 | 3316.3 | 0.223 | 6024.8 | 1291.9 |
| anonymous mmap 4 KiB (syscall only) | 78600.3 | 77171.4 | 0.982 | 30619.5 | 31170.4 |
| anonymous mmap 32 MiB (one call) | 472947150.0 | 475603582.0 | 1.006 | 192646496.9 | 193728546.6 |
| touch one byte per page, 32 MiB | 1490.7 | 1529.4 | 1.026 | 607.2 | 611.3 |
| sched_yield, one runnable task | 4903.6 | 1890.4 | 0.386 | 1956.7 | 770.0 |
| open+close /disk/abibench.tmp (ATA-bound) | 8411393.7 | 17622587.0 | 2.095 | 3347152.3 | 6865051.4 |
| write 1 byte to open /disk file (ATA-bound) | 74345291.0 | 71726308.8 | 0.965 | 28961936.5 | 29216419.1 |
| write 64 bytes to open /disk file (ATA-bound) | 49735822.2 | 57860107.4 | 1.163 | 19375076.8 | 22851543.2 |
| read 64 bytes from /disk file (ATA-bound) | 5145990.2 | 9868515.4 | 1.918 | 2053467.8 | 3844376.9 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 3369.5 | 1962.2..6042.7 |
| futex_eagain_linuxonly | 3639.9 | 2086.0..3774.9 |
| clock_gettime_linuxonly | 2524.4 | 1396.1..2790.5 |
| mmap64_linuxonly | 983718806.0 | 523344986.0..1167461520.0 |
| touch64_linuxonly | 1532.0 | 1008.5..1786.6 |

The `/disk` rows include FerrumFS + ATA PIO latency (one write_file sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The native write is path-based SYS_WRITE_FILE because the native ABI has no fd write for regular files, so write rows compare different APIs.  See docs/ABI_PERFORMANCE.md for the full caveats.

