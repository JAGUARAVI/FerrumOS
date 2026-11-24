# IPC/native-I/O A/B (QEMU TCG)

Same probe binaries, same disk image, alternating one boot per kernel
per run; `cycles` is the median total over runs for the identical
workload (lower median when the run count is even).

| row | baseline | candidate | cand/base |
|---|---:|---:|---:|
| file_read_1m | 416,135,204 | 168,061,086 | 2.48x |
| file_read_512_pattern | 4,779,564 | 5,535,422 | 0.86x |
| file_read_64k_loop | 4,873,066 | 2,946,244 | 1.65x |
| file_write_1m | 244,061,070 | 418,885,466 | 0.58x |
| file_write_2k_pattern | 4,820,010 | 5,869,734 | 0.82x |
| file_write_64k_1call | 5,860,300 | 3,814,386 | 1.54x |
| memfd_read_1m | 185,915,158 | 75,298,660 | 2.47x |
| memfd_write_1m | 350,285,886 | 271,363,298 | 1.29x |
| pipe_ring | 8,985,021,496 | 4,404,794,900 | 2.04x |

`cand/base > 1` means the candidate kernel spent fewer cycles on the same work.

- `file_read_1m`: n=16 bytes=1048576 calls=0 cycles min=81077502 max=1160800942
- `file_read_512_pattern`: n=128 bytes=65536 calls=0 cycles min=5167822 max=130515346
- `file_read_64k_loop`: n=1 bytes=65536 calls=0 cycles min=2709314 max=3063992
- `file_write_1m`: n=1 bytes=1048576 calls=0 cycles min=388634040 max=639738378
- `file_write_2k_pattern`: n=32 bytes=65536 calls=0 cycles min=5666626 max=13790498
- `file_write_64k_1call`: n=1 bytes=65536 calls=0 cycles min=3807814 max=3926340
- `memfd_read_1m`: n=16 bytes=1048576 calls=0 cycles min=45090650 max=546499870
- `memfd_write_1m`: n=1 bytes=1048576 calls=0 cycles min=52075646 max=577150816
- `pipe_ring`: n=2000 bytes=16384000 calls=0 cycles min=2786217612 max=4986213730
