# FFS2 large-image commit latency: ab-final-4

| row | bytes | n | commits | commits/op | commit ms/op | med ms/op | max ms | +meta | -freed | free delta | host ms/op |
|---|---|---|---|---|---|---|---|---|---|---|---|
| w4k | 4096 | 24 | 26 | 1.08 | 5.6 | 6.1 | 21 | 8 | 8 | 24 | 16.0 |
| w4kov | 4096 | 24 | 25 | 1.04 | 5.0 | 6.3 | 21 | 9 | 10 | -16 | 16.0 |
| w4kfs | 4096 | 12 | 13 | 1.08 | 4.8 | 5.4 | 21 | 8 | 8 | 4 | 24.1 |

- pristine image: /tmp/ferrum-ffs2c-bench/ffs2-1536.img
- working image: /dev/shm/ferrum-ffs2commit-work-jbs4arvq/ffs2.img (1536 MiB)
- tsc_mhz=2488.000
- start gen=5 seq=4 free=294308 commits=0
- end gen=69 seq=68 free=294296 commits=64 total_ms=310 max_ms=21 slow=0
- host fsck: fsck.ffs2: clean
