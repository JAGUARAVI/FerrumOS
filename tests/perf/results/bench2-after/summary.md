# ABI benchmark 2 summary: bench2-after

- runs: 3 (medians shown)
- cycles are guest TSC ticks under QEMU TCG; the host is shared, so treat absolute cycles as indicative and the within-boot ratio as the measurement.

| workload | native cyc/op | linux cyc/op | linux/native | native range | linux range |
|---|---:|---:|---:|---:|---:|
| getpid (native vDSO page / Linux syscall) | 1290.1 | 12602.6 | 9.769 | 884..1664 | 10228..23750 |
| gettid | 1340.9 | 13620.1 | 10.158 | 1325..2039 | 10976..14588 |
| clock_gettime (raw trap) | 25034.1 | 13420.3 | 0.536 | 23383..38735 | 11810..15604 |
| uname | 13897.0 | 54557.3 | 3.926 | 9888..19366 | 51421..74667 |
| open+close /tmp file | 578661.0 | 230475.2 | 0.398 | 317230..590858 | 182540..278939 |
| stat(path) | 360872.3 | 184317.7 | 0.511 | 211470..394394 | 141891..184842 |
| fstat(fd) | 28401.7 | 34116.1 | 1.201 | 18491..31978 | 26683..46019 |
| 1-byte read from open /tmp file | 27106.4 | 19064.5 | 0.703 | 17776..27494 | 18513..31011 |
| 8-byte write to open /tmp file | 105622.6 | 55614.3 | 0.527 | 69308..162077 | 50475..113263 |
| dup+close | 45223.0 | 29766.0 | 0.658 | 21566..49853 | 25663..46607 |
| 512 open fds then close, x4 | 425648.9 | 235495.0 | 0.553 | 300215..571022 | 226889..257954 |
| anonymous mmap 4 KiB | 324751.2 | 1866230.3 | 5.747 | 239012..372392 | 1723512..2231949 |
| 1-byte pipe ping-pong | 597315.3 | 235889.2 | 0.395 | 333686..734031 | 181160..385532 |
| futex WAKE, no waiter | 13534.3 | 22847.0 | 1.688 | 11691..15955 | 11243..26987 |
| 16 x 1-byte read via completion ring | 33404.1 | 36241.9 | 1.085 | 13551..78988 | 15265..41958 |

Ratio is Linux/native, so >1 means the native call was cheaper.

