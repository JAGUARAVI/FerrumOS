# ABI benchmark 2 summary: bench2-before

- runs: 3 (medians shown)
- cycles are guest TSC ticks under QEMU TCG; the host is shared, so treat absolute cycles as indicative and the within-boot ratio as the measurement.

| workload | native cyc/op | linux cyc/op | linux/native | native range | linux range |
|---|---:|---:|---:|---:|---:|
| getpid (native vDSO page / Linux syscall) | 49.0 | 10983.1 | 224.019 | 47..1068 | 9826..15028 |
| gettid | 13578.3 | 13287.1 | 0.979 | 8397..14388 | 10147..14299 |
| clock_gettime (raw trap) | 24481.9 | 18862.8 | 0.770 | 16500..24768 | 12476..22248 |
| uname | 15651.3 | 81437.0 | 5.203 | 10900..15810 | 57799..84804 |
| open+close /tmp file | 551258.3 | 395856.5 | 0.718 | 457162..579204 | 286265..411268 |
| stat(path) | 256367.3 | 261804.2 | 1.021 | 241124..282621 | 229437..332841 |
| fstat(fd) | 23515.2 | 49940.7 | 2.124 | 14633..26209 | 44056..52599 |
| 1-byte read from open /tmp file | 26708.1 | 27995.7 | 1.048 | 18469..28834 | 24495..32880 |
| 8-byte write to open /tmp file | 84850.2 | 76434.2 | 0.901 | 68494..93293 | 71496..98197 |
| dup+close | 279711.8 | 69885.4 | 0.250 | 269317..306895 | 59050..87193 |
| 512 open fds then close, x4 | 542674.6 | 381833.8 | 0.704 | 445516..620660 | 373783..503362 |
| anonymous mmap 4 KiB | 310871.0 | 2567087.6 | 8.258 | 305011..349288 | 2257092..3402013 |
| 1-byte pipe ping-pong | 639184.4 | 715544.7 | 1.119 | 624643..735780 | 539333..792469 |
| futex WAKE, no waiter | 109071.8 | 31903.6 | 0.293 | 106938..116113 | 30579..46924 |
| 16 x 1-byte read via completion ring | 3297.1 | 49393.7 | 14.981 | 3242..28301 | 49000..68867 |

Ratio is Linux/native, so >1 means the native call was cheaper.

