# FFS2 write performance: baseline-idle

| abi | row | bytes | n | commits | commits/op | cycles/op | host ms/op | host ms/commit | MiB/s |
|---|---|---|---|---|---|---|---|---|---|
| linux | w1 | 1 | 50 | 52 | 1.04 | 105113511 | 65.5 | 63.0 | 0.000 |
| linux | w2k | 2048 | 50 | 51 | 1.02 | 106098586 | 51.5 | 50.5 | 0.038 |
| linux | w64k | 65536 | 20 | 21 | 1.05 | 147766023 | 74.3 | 70.8 | 0.841 |
| native | nw64k | 65536 | 10 | 321 | 32.10 | 4639481894 | 1886.7 | 58.8 | 0.033 |

- disk: /dev/shm/ferrum-ffs2perf-work-u6fq4gia/disk.img
- scratch: /dev/shm/ferrum-ffs2perf-work-u6fq4gia
- saved image: /dev/shm/ab-base.img
- tsc_mhz=2724.000
- start gen=9 seq=8
- linux/w1: kernel commit lines=52 ms p50=8 min=5 max=56
- linux/w2k: kernel commit lines=51 ms p50=9 min=7 max=67
- linux/w64k: kernel commit lines=21 ms p50=9 min=7 max=37
- native/nw64k: kernel commit lines=321 ms p50=11 min=7 max=72
- end gen=454 seq=453 commits=445
- host fsck: fsck.ffs2: clean
