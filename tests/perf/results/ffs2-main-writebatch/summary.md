# FFS2 write performance: main-writebatch

| abi | row | bytes | n | commits | commits/op | cycles/op | host ms/op | host ms/commit | MiB/s |
|---|---|---|---|---|---|---|---|---|---|
| native | nw64k | 65536 | 10 | 11 | 1.10 | 109170877 | 56.3 | 51.1 | 1.111 |

- disk: /dev/shm/ferrum-ffs2perf-work-apflyiuc/disk.img
- scratch: /dev/shm/ferrum-ffs2perf-work-apflyiuc
- tsc_mhz=2586.000
- start gen=9 seq=8
- end gen=20 seq=19 commits=11
- host fsck: fsck.ffs2: clean
