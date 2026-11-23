# ABI benchmark summary: m1-opt

- runs: 2 (medians shown)
- kernel-calibrated TSC: 7244000000 Hz (7.244 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 17.5 | 7832.2 | 448.650 | 2.0 | 722.2 |
| getppid round-trip | 18.7 | 8094.5 | 432.160 | 2.2 | 784.7 |
| open+close /tmp/abibench.tmp | 90726.7 | 102401.3 | 1.129 | 10185.2 | 11254.5 |
| write 1 byte to open /tmp file | 182388.7 | 46001.6 | 0.252 | 19795.4 | 4889.4 |
| write 64 bytes to open /tmp file | 218451.3 | 35879.2 | 0.164 | 21635.1 | 3708.3 |
| read 1 byte from open /tmp file | 7550.6 | 10515.0 | 1.393 | 856.9 | 1235.2 |
| anonymous mmap 4 KiB (syscall only) | 231598.5 | 675957.5 | 2.919 | 24366.4 | 81078.7 |
| anonymous mmap 32 MiB (one call) | 1262651970.0 | 480287.0 | 0.000 | 142299048.5 | 53780.8 |
| touch one byte per page, 32 MiB | 1522.2 | 206372.8 | 135.572 | 169.6 | 22736.1 |
| sched_yield, one runnable task | 532793.6 | 530483.8 | 0.996 | 54802.4 | 62387.6 |
| sched_yield, two runnable tasks (100 iters) | 70938915.7 | 65256164.3 | 0.920 | 7814064.7 | 7295716.5 |
| open+close /disk/abibench.tmp (ATA-bound) | 117190075.5 | 93703701.7 | 0.800 | 11378081.3 | 9367822.5 |
| write 1 byte to open /disk file (ATA-bound) | 1477179859.1 | 682354824.6 | 0.462 | 157619507.0 | 74095945.1 |
| write 64 bytes to open /disk file (ATA-bound) | 1176818902.8 | 973584243.5 | 0.827 | 121525138.3 | 101519354.9 |
| read 64 bytes from /disk file (ATA-bound) | 71742770.0 | 52497290.0 | 0.732 | 7178595.2 | 5773202.6 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 9665.0 | 4419.1..14910.9 |
| futex_eagain_linuxonly | 9538.5 | 4123.7..14953.4 |
| clock_gettime_linuxonly | 3409.9 | 3379.3..3440.5 |

The `/disk` rows include FerrumFS + ATA PIO latency (one write_file sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The native write is path-based SYS_WRITE_FILE because the native ABI has no fd write for regular files, so write rows compare different APIs.  See docs/ABI_PERFORMANCE.md for the full caveats.

