# ABI benchmark 2 summary: bench2-m3

- runs: 3 (medians shown)
- cycles are guest TSC ticks under QEMU TCG; the host is shared, so treat absolute cycles as indicative and the within-boot ratio as the measurement.

| workload | native cyc/op | linux cyc/op | linux/native | native range | linux range |
|---|---:|---:|---:|---:|---:|
| getpid (native vDSO page / Linux syscall) | 52.6 | 23218.3 | 441.433 | 26..234 | 2670..68982 |
| gettid | 79.1 | 12931.9 | 163.448 | 78..108 | 2985..20923 |
| clock_gettime (raw trap) | 23452.3 | 29617.7 | 1.263 | 20287..27122 | 20672..48616 |
| open+close /tmp file | 488377.2 | 325536.1 | 0.667 | 479512..591437 | 189362..900726 |
| stat(path) | 227749.7 | 198504.1 | 0.872 | 226440..424124 | 101196..297472 |
| fstat(fd) | 173736.5 | 15004.9 | 0.086 | 95017..265710 | 9789..179288 |
| 1-byte read from open /tmp file | 6898.0 | 34191.4 | 4.957 | 5092..38310 | 10047..44060 |
| 8-byte write to open /tmp file | 98267.1 | 68900.6 | 0.701 | 94055..159224 | 61153..100819 |
| dup+close | 11744.3 | 10429.3 | 0.888 | 9118..72345 | 6445..182855 |
| 512 open fds then close, x4 | 319875.8 | 299343.9 | 0.936 | 116109..388869 | 290569..392453 |
| anonymous mmap 4 KiB | 386107.2 | 2600676.0 | 6.736 | 336094..542716 | 1745830..3862394 |
| 1-byte pipe ping-pong | 945509.9 | 152610.0 | 0.161 | 133242..1051490 | 78280..1107338 |
| futex WAKE, no waiter | 3679.6 | 39907.9 | 10.846 | 3033..14616 | 22822..54251 |
| 16 x 1-byte read via completion ring | 27472.0 | 23278.4 | 0.847 | 15561..33695 | 8369..50138 |

Ratio is Linux/native, so >1 means the native call was cheaper.

