# FFS2 write performance: baseline

| abi | row | bytes | n | commits | commits/op | cycles/op | host ms/op | host ms/commit | MiB/s |
|---|---|---|---|---|---|---|---|---|---|
| linux | w1 | 1 | 50 | 52 | 1.04 | 1743094219 | 987.4 | 949.4 | 0.000 |
| linux | w2k | 2048 | 50 | 51 | 1.02 | 1672479595 | 785.4 | 770.0 | 0.002 |
| linux | w64k | 65536 | 20 | 21 | 1.05 | 2708785053 | 1236.3 | 1177.4 | 0.051 |
| native | nw64k | 65536 | 10 | 321 | 32.10 | 84539210837 | 34169.3 | 1064.5 | 0.002 |

- disk: /dev/shm/ferrum-ffs2perf-work-asyl0_mu/disk.img
- scratch: /dev/shm/ferrum-ffs2perf-work-asyl0_mu
- saved image: /dev/shm/ab-base.img
- tsc_mhz=8694.000
- start gen=9 seq=8
- linux/w1: kernel commit lines=52 ms p50=110 min=1 max=484
- linux/w2k: kernel commit lines=51 ms p50=70 min=1 max=483
- linux/w64k: kernel commit lines=21 ms p50=41 min=2 max=549
- native/nw64k: kernel commit lines=321 ms p50=112 min=1 max=1370
- end gen=454 seq=453 commits=445
- host fsck: fsck.ffs2: clean
