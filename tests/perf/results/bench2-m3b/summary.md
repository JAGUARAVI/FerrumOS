# ABI benchmark 2 summary: bench2-m3b

- runs: 3 (medians shown)
- cycles are guest TSC ticks under QEMU TCG; the host is shared, so treat absolute cycles as indicative and the within-boot ratio as the measurement.

| workload | native cyc/op | linux cyc/op | linux/native | native range | linux range |
|---|---:|---:|---:|---:|---:|
| getpid (native vDSO page / Linux syscall) | 44.1 | 58203.6 | 1319.001 | 32..58 | 18268..68293 |
| gettid | 178.5 | 50397.7 | 282.343 | 74..6416 | 20883..60074 |
| clock_gettime (raw trap) | 37793.3 | 31338.6 | 0.829 | 13011..98995 | 21134..149763 |
| open+close /tmp file | 679574.8 | 528184.7 | 0.777 | 629687..731542 | 450852..979202 |
| stat(path) | 557737.7 | 558388.0 | 1.001 | 410288..689805 | 270968..883407 |
| fstat(fd) | 51873.9 | 97969.1 | 1.889 | 21774..59261 | 22414..119653 |
| 1-byte read from open /tmp file | 44350.4 | 37504.3 | 0.846 | 36459..150354 | 4297..197313 |
| 8-byte write to open /tmp file | 100203.3 | 97206.3 | 0.970 | 99062..198223 | 91762..103580 |
| dup+close | 59783.7 | 49970.8 | 0.836 | 43719..79625 | 21261..58540 |
| 512 open fds then close, x4 | 507518.5 | 490675.3 | 0.967 | 491035..957380 | 271386..564547 |
| anonymous mmap 4 KiB | 618694.0 | 5152471.5 | 8.328 | 193444..808376 | 2585261..5188822 |
| 1-byte pipe ping-pong | 906453.8 | 191077.5 | 0.211 | 806177..2879014 | 134224..1039467 |
| futex WAKE, no waiter | 19538.9 | 55697.0 | 2.851 | 2117..63478 | 37611..123902 |
| 16 x 1-byte read via completion ring | 5100.1 | 3789.8 | 0.743 | 2335..215213 | 1831..7674 |

Ratio is Linux/native, so >1 means the native call was cheaper.

