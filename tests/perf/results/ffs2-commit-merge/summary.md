# FFS2 large-image commit latency: merge

| row | bytes | n | commits | commits/op | commit ms/op | med ms/op | max ms | +meta | -freed | free delta | host ms/op |
|---|---|---|---|---|---|---|---|---|---|---|---|
| w4k | 4096 | 24 | 26 | 1.08 | 15.3 | 7.3 | 45 | 8 | 8 | 24 | 51.0 |
| w4kov | 4096 | 24 | 25 | 1.04 | 11.1 | 9.6 | 45 | 9 | 10 | -16 | 55.9 |
| w4kfs | 4096 | 12 | 13 | 1.08 | 7.8 | 4.0 | 45 | 8 | 8 | 4 | 60.4 |

- pristine image: /tmp/ferrum-ffs2c-bench/ffs2-1536.img
- working image: /dev/shm/ferrum-ffs2commit-work-5mczzeys/ffs2.img (1536 MiB)
- tsc_mhz=4187.000
- start gen=5 seq=4 free=294308 commits=0
- end gen=69 seq=68 free=294296 commits=64 total_ms=727 max_ms=45 slow=0
- host fsck: fsck.ffs2: clean
