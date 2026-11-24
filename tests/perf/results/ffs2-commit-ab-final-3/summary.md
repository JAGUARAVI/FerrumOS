# FFS2 large-image commit latency: ab-final-3

| row | bytes | n | commits | commits/op | commit ms/op | med ms/op | max ms | +meta | -freed | free delta | host ms/op |
|---|---|---|---|---|---|---|---|---|---|---|---|
| w4k | 4096 | 24 | 26 | 1.08 | 5.8 | 6.0 | 18 | 8 | 8 | 24 | 15.5 |
| w4kov | 4096 | 24 | 25 | 1.04 | 6.3 | 7.7 | 18 | 9 | 10 | -16 | 17.7 |
| w4kfs | 4096 | 12 | 13 | 1.08 | 5.6 | 6.0 | 18 | 8 | 8 | 4 | 26.7 |

- pristine image: /tmp/ferrum-ffs2c-bench/ffs2-1536.img
- working image: /dev/shm/ferrum-ffs2commit-work-77syt9km/ffs2.img (1536 MiB)
- tsc_mhz=2511.000
- start gen=5 seq=4 free=294308 commits=0
- end gen=69 seq=68 free=294296 commits=64 total_ms=357 max_ms=18 slow=0
- host fsck: fsck.ffs2: clean
