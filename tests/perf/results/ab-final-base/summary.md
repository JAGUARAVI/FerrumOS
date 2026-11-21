# ABI benchmark summary: baseline kernel

- runs: 10 (medians shown)
- kernel-calibrated TSC: 2525000000 Hz (2.525 GHz)
- cycles are guest TSC ticks under QEMU TCG, not real hardware

| workload | native cyc/op | linux cyc/op | linux/native | native ns/op | linux ns/op |
|---|---:|---:|---:|---:|---:|
| getpid round-trip | 2129.9 | 437.9 | 0.206 | 854.8 | 173.8 |
| getppid round-trip | 2377.9 | 456.6 | 0.192 | 920.3 | 182.9 |
| open+close /tmp/abibench.tmp | 18697.8 | 8071.9 | 0.432 | 7322.2 | 3192.4 |
| write 1 byte to open /tmp file | 40805.5 | 2037.9 | 0.050 | 16285.6 | 809.9 |
| write 64 bytes to open /tmp file | 43367.0 | 3699.6 | 0.085 | 17424.8 | 1462.7 |
| read 1 byte from open /tmp file | 6900.5 | 2272.0 | 0.329 | 2756.3 | 900.2 |
| anonymous mmap 4 KiB (syscall only) | 35630.5 | 32671.8 | 0.917 | 14158.9 | 12914.6 |
| anonymous mmap 32 MiB (one call) | 259354964.0 | 249830937.0 | 0.963 | 103058416.8 | 98857094.9 |
| touch one byte per page, 32 MiB | 969.5 | 926.7 | 0.956 | 388.0 | 367.1 |
| sched_yield, one runnable task | 2884.4 | 794.7 | 0.276 | 1141.4 | 316.0 |
| sched_yield, two runnable tasks (100 iters) | 25069324.1 | 25007035.2 | 0.998 | 10010256.2 | 9982418.8 |
| open+close /disk/abibench.tmp (ATA-bound) | 7037281.6 | 5563641.4 | 0.791 | 2792673.4 | 2228695.1 |
| write 1 byte to open /disk file (ATA-bound) | 41450746.6 | 32537997.5 | 0.785 | 16188055.2 | 12749624.5 |
| write 64 bytes to open /disk file (ATA-bound) | 35138851.1 | 32319728.8 | 0.920 | 14039264.3 | 12904414.6 |
| read 64 bytes from /disk file (ATA-bound) | 3835150.7 | 3665183.3 | 0.956 | 1532008.7 | 1469231.9 |

Linux-only probes (no native equivalent):

| workload | median cyc/op | range |
|---|---:|---:|
| futex_wake_linuxonly | 1408.6 | 1356.0..2602.5 |
| futex_eagain_linuxonly | 1104.0 | 1040.8..1914.2 |
| clock_gettime_linuxonly | 1598.5 | 1398.9..2387.6 |
| mmap64_linuxonly | 524323264.0 | 505208838.0..928188280.0 |
| touch64_linuxonly | 924.9 | 893.7..1453.2 |

The `/disk` rows include FerrumFS + ATA PIO latency (one write_file sync costs tens of ms under TCG) and are not ABI-dominated; `/tmp` rows are heap-backed.  The native write is path-based SYS_WRITE_FILE because the native ABI has no fd write for regular files, so write rows compare different APIs.  See docs/ABI_PERFORMANCE.md for the full caveats.

