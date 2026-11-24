# IPC/native-I/O A/B (QEMU TCG)

Same probe binaries, same disk image, alternating one boot per kernel
per run; `cycles` is the median total over runs for the identical
workload (lower median when the run count is even).

| row | baseline | candidate | cand/base |
|---|---:|---:|---:|
| file_read_1m | 578,607,230 | 165,861,972 | 3.49x |
| file_write_1m | 547,852,400 | 194,772,588 | 2.81x |
| memfd_read_1m | 372,170,286 | 197,168,112 | 1.89x |
| memfd_write_1m | 202,338,924 | 403,291,680 | 0.50x |
| pipe_ring | 8,817,436,022 | 4,363,307,256 | 2.02x |

`cand/base > 1` means the candidate kernel spent fewer cycles on the same work.

- `file_read_1m`: n=16 bytes=1048576 calls=0 cycles min=52958044 max=412822604
- `file_write_1m`: n=1 bytes=1048576 calls=0 cycles min=62487816 max=554042362
- `memfd_read_1m`: n=16 bytes=1048576 calls=0 cycles min=189463004 max=1427269416
- `memfd_write_1m`: n=1 bytes=1048576 calls=0 cycles min=50072856 max=764494772
- `pipe_ring`: n=2000 bytes=16384000 calls=0 cycles min=2369549060 max=4946752624
