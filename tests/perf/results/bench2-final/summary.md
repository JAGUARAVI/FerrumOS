# ABI benchmark 2 summary: bench2-final

- runs: 3 (medians shown)
- cycles are guest TSC ticks under QEMU TCG; the host is shared, so treat absolute cycles as indicative and the within-boot ratio as the measurement.

| workload | native cyc/op | linux cyc/op | linux/native | native range | linux range |
|---|---:|---:|---:|---:|---:|
| getpid (native vDSO page / Linux syscall) | 151.3 | 15978.3 | 105.574 | 48..1384 | 12773..17754 |
| gettid | 76.3 | 12374.0 | 162.157 | 75..1127 | 12313..12579 |
| clock_gettime (raw trap) | 20695.5 | 15162.9 | 0.733 | 19441..30844 | 14502..18807 |
| uname | 10861.8 | 69397.3 | 6.389 | 7399..15569 | 57811..73518 |
| open+close /tmp file | 282976.0 | 214178.5 | 0.757 | 250758..298667 | 199891..260704 |
| stat(path) | 211700.5 | 234590.7 | 1.108 | 155277..258523 | 223350..258806 |
| fstat(fd) | 17853.0 | 41239.5 | 2.310 | 12237..42187 | 37956..46502 |
| 1-byte read from open /tmp file | 11873.2 | 25385.5 | 2.138 | 11627..16496 | 24061..29249 |
| 8-byte write to open /tmp file | 58494.0 | 76134.0 | 1.302 | 50309..58562 | 60733..80645 |
| dup+close | 27390.5 | 34639.2 | 1.265 | 21678..28700 | 31382..37473 |
| 512 open fds then close, x4 | 293306.2 | 261908.7 | 0.893 | 265740..303786 | 195230..287764 |
| anonymous mmap 4 KiB | 242136.9 | 2024956.8 | 8.363 | 213075..281343 | 1760958..2245135 |
| 1-byte pipe ping-pong | 422862.7 | 507761.6 | 1.201 | 422290..496344 | 302259..655135 |
| futex WAKE, no waiter | 8567.5 | 34532.2 | 4.031 | 8046..11181 | 31446..40231 |
| 16 x 1-byte read via completion ring | 39939.7 | 46818.4 | 1.172 | 37256..82665 | 44638..48334 |

Ratio is Linux/native, so >1 means the native call was cheaper.

