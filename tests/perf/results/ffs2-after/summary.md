# FFS2 write performance: after

| abi | row | bytes | n | commits | commits/op | cycles/op | host ms/op | host ms/commit | MiB/s |
|---|---|---|---|---|---|---|---|---|---|
| linux | w1 | 1 | 50 | 52 | 1.04 | 531329118 | 350.2 | 336.7 | 0.000 |
| linux | w2k | 2048 | 50 | 51 | 1.02 | 1670373609 | 715.2 | 701.1 | 0.003 |
| linux | w64k | 65536 | 20 | 21 | 1.05 | 4397052661 | 1962.9 | 1869.5 | 0.032 |
| native | nw64k | 65536 | 10 | 321 | 32.10 | 30253573331 | 12458.7 | 388.1 | 0.005 |

- disk: /dev/shm/ferrum-ffs2perf-work-t3kz80h2/disk.img
- scratch: /dev/shm/ferrum-ffs2perf-work-t3kz80h2
- saved image: /dev/shm/ab-after.img
- tsc_mhz=23035.000
- start gen=9 seq=8
- end gen=454 seq=453 commits=445
- host fsck: fsck.ffs2: clean
