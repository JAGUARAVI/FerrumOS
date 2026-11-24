# FFS2 write performance: ab-base-1

| abi | row | bytes | n | commits | commits/op | cycles/op | host ms/op | host ms/commit | MiB/s |
|---|---|---|---|---|---|---|---|---|---|
| linux | w1 | 1 | 50 | 52 | 1.04 | 3183080911 | 1780.9 | 1712.4 | 0.000 |
| linux | w64k | 65536 | 20 | 21 | 1.05 | 2203725570 | 963.8 | 917.9 | 0.065 |

- disk: /dev/shm/ab-base.img
- scratch: /dev/shm/ferrum-ffs2perf-work-n_yecjru
- tsc_mhz=40683.000
- start gen=9 seq=8
- linux/w1: kernel commit lines=52 ms p50=34 min=0 max=259
- linux/w64k: kernel commit lines=21 ms p50=5 min=0 max=54
- end gen=82 seq=81 commits=73
