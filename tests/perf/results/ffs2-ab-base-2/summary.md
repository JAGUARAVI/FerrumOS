# FFS2 write performance: ab-base-2

| abi | row | bytes | n | commits | commits/op | cycles/op | host ms/op | host ms/commit | MiB/s |
|---|---|---|---|---|---|---|---|---|---|
| linux | w1 | 1 | 50 | 51 | 1.02 | 2725054712 | 1531.4 | 1501.4 | 0.000 |
| linux | w64k | 65536 | 20 | 21 | 1.05 | 3990009428 | 1815.3 | 1728.9 | 0.034 |

- disk: /dev/shm/ab-base.img
- scratch: /dev/shm/ferrum-ffs2perf-work-t90ep85h
- tsc_mhz=39889.000
- start gen=82 seq=81
- linux/w1: kernel commit lines=51 ms p50=25 min=0 max=245
- linux/w64k: kernel commit lines=21 ms p50=24 min=0 max=165
- end gen=154 seq=153 commits=72
