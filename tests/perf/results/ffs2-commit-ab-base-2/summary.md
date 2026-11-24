# FFS2 large-image commit latency: ab-base-2

| row | bytes | n | commits | commits/op | commit ms/op | med ms/op | max ms | +meta | -freed | free delta | host ms/op |
|---|---|---|---|---|---|---|---|---|---|---|---|
| w4k | 4096 | 24 | 26 | 1.08 | 173.5 | 158.8 | 221 | 145 | 145 | 24 | 189.3 |
| w4kov | 4096 | 24 | 25 | 1.04 | 130.1 | 120.6 | 221 | 144 | 145 | -16 | 143.5 |
| w4kfs | 4096 | 12 | 13 | 1.08 | 198.2 | 196.4 | 248 | 145 | 145 | 4 | 223.7 |

- pristine image: /tmp/ferrum-ffs2c-bench/ffs2-1536.img
- working image: /dev/shm/ferrum-ffs2commit-work-g6l5zthb/ffs2.img (1536 MiB)
- tsc_mhz=2492.000
- start gen=5 seq=4 free=294308 commits=0
- end gen=69 seq=68 free=294296 commits=64 total_ms=9665 max_ms=248 slow=0
- host fsck: fsck.ffs2: clean
- FAIL: w4k: commit rewrote 145 metadata blocks (bound 32); derived-tree incremental path-copy regressed
- FAIL: w4kov: commit rewrote 144 metadata blocks (bound 32); derived-tree incremental path-copy regressed
- FAIL: w4kfs: commit rewrote 145 metadata blocks (bound 32); derived-tree incremental path-copy regressed
