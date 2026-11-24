# FFS2 write performance: ab-after-1

| abi | row | bytes | n | commits | commits/op | cycles/op | host ms/op | host ms/commit | MiB/s |
|---|---|---|---|---|---|---|---|---|---|
| linux | w1 | 1 | 50 | 52 | 1.04 | 728119283 | 496.1 | 477.1 | 0.000 |
| linux | w64k | 65536 | 20 | 21 | 1.05 | 1779630901 | 812.2 | 773.5 | 0.077 |

- disk: /dev/shm/ab-after.img
- scratch: /dev/shm/ferrum-ffs2perf-work-8jaio4o9
- tsc_mhz=20954.000
- start gen=9 seq=8
- end gen=82 seq=81 commits=73
