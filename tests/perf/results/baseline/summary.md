# ABI benchmark summary: baseline

- runs: 5 (medians shown)
- kernel-calibrated TSC: 2496000000 Hz (2.496 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 2552.4 | 779.3 | 0.305 | 1022.6 | 312.2 |
| getppid round-trip | 2934.5 | 830.7 | 0.283 | 1175.7 | 332.8 |
| open+close /tmp/abibench.tmp | 23827.5 | 13856.1 | 0.582 | 9546.3 | 5551.3 |
| write 1 byte to open /tmp file | 66981.3 | 2931.9 | 0.044 | 26835.5 | 1174.7 |
| write 64 bytes to open /tmp file | 68594.2 | 5849.6 | 0.085 | 27481.6 | 2343.6 |
| read 1 byte from open /tmp file | 12022.4 | 4018.8 | 0.334 | 4816.7 | 1610.1 |
| anonymous mmap 4 KiB (syscall only) | 67425.9 | 55768.4 | 0.827 | 27013.6 | 22343.1 |
| anonymous mmap 32 MiB (one call) | 484306902.0 | 439264524.0 | 0.907 | 194033213.9 | 175987389.4 |
| touch one byte per page, 32 MiB | 1402.7 | 1398.1 | 0.997 | 562.0 | 560.1 |
| sched_yield, one runnable task | 5038.3 | 1462.9 | 0.290 | 2018.5 | 586.1 |
| sched_yield, two runnable tasks (100 iters) | 25266264.3 | 25249038.9 | 0.999 | 10122702.1 | 10115800.9 |
| open+close /disk/abibench.tmp (ATA-bound) | 7751736.2 | 6656776.9 | 0.859 | 3105663.5 | 2666977.9 |
| write 1 byte to open /disk file (ATA-bound) | 49323146.7 | 37719700.4 | 0.765 | 19760876.1 | 15112059.5 |
| write 64 bytes to open /disk file (ATA-bound) | 42696884.6 | 38646647.9 | 0.905 | 17106123.6 | 15483432.7 |
| read 64 bytes from /disk file (ATA-bound) | 4645774.2 | 4507199.3 | 0.970 | 1861287.7 | 1805769.0 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 2557.7 | 1440.9..2639.6 |
| futex_eagain_linuxonly | 1942.1 | 1097.1..1967.2 |
| clock_gettime_linuxonly | 2395.6 | 1663.6..2492.9 |
| mmap64_linuxonly | 899068504.0 | 535890698.0..941779188.0 |
| touch64_linuxonly | 1398.2 | 962.0..1488.2 |

The `/disk` rows include FerrumFS + ATA PIO latency (one write_file sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The native write is path-based SYS_WRITE_FILE because the native ABI has no fd write for regular files, so write rows compare different APIs.  See docs/ABI_PERFORMANCE.md for the full caveats.

