# FFS2 write performance: ab-after-3

| abi | row | bytes | n | commits | commits/op | cycles/op | host ms/op | host ms/commit | MiB/s |
|---|---|---|---|---|---|---|---|---|---|
| linux | w1 | 1 | 50 | 51 | 1.02 | 1077048525 | 1070.1 | 1049.1 | 0.000 |
| linux | w64k | 65536 | 20 | 21 | 1.05 | 1720385826 | 764.4 | 728.0 | 0.082 |

- disk: /dev/shm/ab-after.img
- scratch: /dev/shm/ferrum-ffs2perf-work-ml9wy73_
- tsc_mhz=31882.000
- start gen=154 seq=153
- end gen=226 seq=225 commits=72
