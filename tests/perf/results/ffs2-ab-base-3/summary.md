# FFS2 write performance: ab-base-3

| abi | row | bytes | n | commits | commits/op | cycles/op | host ms/op | host ms/commit | MiB/s |
|---|---|---|---|---|---|---|---|---|---|
| linux | w1 | 1 | 50 | 51 | 1.02 | 2328446219 | 1388.8 | 1361.6 | 0.000 |
| linux | w64k | 65536 | 20 | 21 | 1.05 | 2499770621 | 1099.7 | 1047.3 | 0.057 |

- disk: /dev/shm/ab-base.img
- scratch: /dev/shm/ferrum-ffs2perf-work-x2vd040t
- tsc_mhz=11779.000
- start gen=154 seq=153
- linux/w1: kernel commit lines=51 ms p50=83 min=0 max=662
- linux/w64k: kernel commit lines=21 ms p50=22 min=1 max=350
- end gen=226 seq=225 commits=72
