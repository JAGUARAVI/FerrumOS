# FFS2 write performance: ab-after-2

| abi | row | bytes | n | commits | commits/op | cycles/op | host ms/op | host ms/commit | MiB/s |
|---|---|---|---|---|---|---|---|---|---|
| linux | w1 | 1 | 50 | 51 | 1.02 | 1728000121 | 1094.4 | 1072.9 | 0.000 |
| linux | w64k | 65536 | 20 | 21 | 1.05 | 3358188662 | 1504.5 | 1432.8 | 0.042 |

- disk: /dev/shm/ab-after.img
- scratch: /dev/shm/ferrum-ffs2perf-work-t328nif4
- tsc_mhz=28195.000
- start gen=82 seq=81
- end gen=154 seq=153 commits=72
