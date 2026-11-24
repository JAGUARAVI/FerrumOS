# FFS2 write performance: after-idle

| abi | row | bytes | n | commits | commits/op | cycles/op | host ms/op | host ms/commit | MiB/s |
|---|---|---|---|---|---|---|---|---|---|
| linux | w1 | 1 | 50 | 52 | 1.04 | 21569520 | 17.7 | 17.1 | 0.000 |
| linux | w2k | 2048 | 50 | 51 | 1.02 | 33652378 | 16.4 | 16.1 | 0.119 |
| linux | w64k | 65536 | 20 | 21 | 1.05 | 78070655 | 42.4 | 40.4 | 1.475 |
| native | nw64k | 65536 | 10 | 321 | 32.10 | 1019260694 | 427.4 | 13.3 | 0.146 |

- disk: /dev/shm/ferrum-ffs2perf-work-31s1oeju/disk.img
- scratch: /dev/shm/ferrum-ffs2perf-work-31s1oeju
- saved image: /dev/shm/ab-after.img
- tsc_mhz=2575.000
- start gen=9 seq=8
- end gen=454 seq=453 commits=445
- host fsck: fsck.ffs2: clean
