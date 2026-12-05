# ABI benchmark 2 summary: bench2-final2

- runs: 3 (medians shown)
- cycles are guest TSC ticks under QEMU TCG; the host is shared, so treat absolute cycles as indicative and the within-boot ratio as the measurement.

| workload | native cyc/op | linux cyc/op | linux/native | native range | linux range |
|---|---:|---:|---:|---:|---:|
| getpid (native vDSO page / Linux syscall) | 53.3 | 19222.7 | 360.644 | 45..54 | 10494..22111 |
| gettid | 75.0 | 28676.0 | 382.153 | 73..7603 | 10985..29111 |
| clock_gettime (raw trap) | 39980.3 | 40362.9 | 1.010 | 22349..49710 | 37247..60658 |
| uname | 22453.6 | 110204.7 | 4.908 | 19464..29847 | 81715..118344 |
| open+close /tmp file | 470877.9 | 606291.4 | 1.288 | 224963..594304 | 100487..700111 |
| stat(path) | 180153.0 | 303467.5 | 1.684 | 110716..224043 | 197008..370027 |
| fstat(fd) | 4918.5 | 18680.0 | 3.798 | 2928..8943 | 15682..79765 |
| 1-byte read from open /tmp file | 34513.2 | 41882.1 | 1.214 | 2514..37425 | 34617..91461 |
| 8-byte write to open /tmp file | 52921.2 | 62568.2 | 1.182 | 43404..147450 | 42025..93931 |
| dup+close | 8623.4 | 5620.2 | 0.652 | 8091..10989 | 5510..11966 |
| 512 open fds then close, x4 | 500409.8 | 407530.8 | 0.814 | 464958..570743 | 371204..651487 |
| anonymous mmap 4 KiB | 263912.3 | 2811996.9 | 10.655 | 230850..996784 | 2179664..4014179 |
| 1-byte pipe ping-pong | 785007.9 | 813028.6 | 1.036 | 184932..1701167 | 143492..993553 |
| futex WAKE, no waiter | 2788.8 | 38680.6 | 13.870 | 2495..35610 | 21903..63401 |
| 16 x 1-byte read via completion ring | 16026.7 | 15363.5 | 0.959 | 13990..17101 | 14385..37675 |

Ratio is Linux/native, so >1 means the native call was cheaper.

