# FFS2 large-image commit latency: ab-base-1

| row | bytes | n | commits | commits/op | commit ms/op | med ms/op | max ms | +meta | -freed | free delta | host ms/op |
|---|---|---|---|---|---|---|---|---|---|---|---|
| w4k | 4096 | 24 | 26 | 1.08 | 614.8 | 547.9 | 1068 | 145 | 145 | 24 | 704.1 |
| w4kov | 4096 | 24 | 25 | 1.04 | 438.6 | 421.5 | 1068 | 145 | 146 | -16 | 493.8 |
| w4kfs | 4096 | 12 | 13 | 1.08 | 286.2 | 275.7 | 1068 | 145 | 145 | 4 | 349.9 |

- pristine image: /tmp/ferrum-ffs2c-bench/ffs2-1536.img
- working image: /dev/shm/ferrum-ffs2commit-work-y1m4bfz2/ffs2.img (1536 MiB)
- tsc_mhz=2551.000
- start gen=5 seq=4 free=294308 commits=0
- end gen=69 seq=68 free=294296 commits=64 total_ms=28715 max_ms=1068 slow=54
- host fsck: fsck.ffs2: clean
- FAIL: w4k: commit rewrote 145 metadata blocks (bound 32); derived-tree incremental path-copy regressed
- FAIL: w4kov: commit rewrote 145 metadata blocks (bound 32); derived-tree incremental path-copy regressed
- FAIL: w4kfs: commit rewrote 145 metadata blocks (bound 32); derived-tree incremental path-copy regressed

Slow-commit samples:
- w4k: +meta=145 -freed=145 free=294308 ms=712
- w4k: +meta=143 -freed=143 free=294308 ms=328
- w4k: +meta=145 -freed=145 free=294307 ms=314
