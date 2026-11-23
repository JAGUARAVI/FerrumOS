# Native ABI M1 probe: m2-base-pre

- QEMU TCG guest TSC ticks; medians are minimum cycles/op over repeated runs
- ratios are measured inside one boot; higher is better

| row | baseline cyc/op | candidate cyc/op |
|---|---:|---:|
| clock_mono_trap | n/a | 8881.3 |
| clock_mono_vdso | n/a | 1981.3 |
| clock_real_trap | n/a | 11482.5 |
| clock_real_vdso | n/a | 719.8 |
| getpid_uid_gid | n/a | 25.7 |
| poll16_empty | n/a | 394479.1 |
| read4_pipe | n/a | 404699.2 |
| read8_memfd | n/a | 165152.7 |
| readv4_pipe | n/a | 404547.5 |
| readv8_memfd | n/a | 127008.7 |
| regpoll16_empty | n/a | 101911.7 |
| write4_pipe | n/a | 249444.4 |
| write8_memfd | n/a | 152720.2 |
| writev4_pipe | n/a | 239314.8 |
| writev8_memfd | n/a | 91525.1 |

| within-boot ratio | baseline | candidate |
|---|---:|---:|
| trap clock / vDSO clock | n/a | 4.483 |
| 4 writes / writev(4), pipe | n/a | 1.042 |
| 4 reads / readv(4), pipe | n/a | 1.000 |
| 8 writes / writev(8), memfd | n/a | 1.669 |
| 8 reads / readv(8), memfd | n/a | 1.300 |
| poll(16) / registered poll(16) | n/a | 3.871 |

Candidate features: clock=1, iovec=1, pollset=0, vdso_v2=1, vdso_v3=0

