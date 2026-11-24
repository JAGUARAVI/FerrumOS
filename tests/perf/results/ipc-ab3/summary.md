# IPC/native-I/O A/B (QEMU TCG)

Same probe binaries, same disk image, one boot per kernel per run;
`cycles` is the minimum total over runs for the identical workload.

| row | baseline | candidate | cand/base |
|---|---:|---:|---:|
| epoll_wake | 5,383,271,094 | 212,849,500 | 25.29x |
| file_read_1m | 52,178,034 | 65,134,740 | 0.80x |
| file_write_1m | 213,937,656 | 398,516,054 | 0.54x |
| getdents | 987,745,686 | 228,454,692 | 4.32x |
| memfd_read_1m | 58,053,808 | 49,727,154 | 1.17x |
| memfd_write_1m | 68,782,382 | 171,013,842 | 0.40x |
| mincore | 194,929,422 | 4,907,164 | 39.72x |
| pipe_ring | 8,194,130,142 | 3,431,044,576 | 2.39x |
| pipe_stream | 5,254,982,088 | 3,376,117,696 | 1.56x |
| poll_batch | 1,535,146,986 | 771,778,918 | 1.99x |
| unix_stream | 174,038,878 | 353,723,348 | 0.49x |

`cand/base > 1` means the candidate kernel spent fewer cycles on the same work.

- `epoll_wake`: n=200 bytes=200 calls=200
- `file_read_1m`: n=16 bytes=1048576 calls=0
- `file_write_1m`: n=1 bytes=1048576 calls=0
- `getdents`: n=9900 bytes=160 calls=160
- `memfd_read_1m`: n=16 bytes=1048576 calls=0
- `memfd_write_1m`: n=1 bytes=1048576 calls=0
- `mincore`: n=51200 bytes=51200 calls=50
- `pipe_ring`: n=2000 bytes=16384000 calls=0
- `pipe_stream`: n=64 bytes=4194304 calls=64
- `poll_batch`: n=1000 bytes=64000 calls=128
- `unix_stream`: n=16 bytes=1048576 calls=16
