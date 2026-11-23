# Native ABI M1 probe: final

- QEMU TCG guest TSC ticks; medians are minimum cycles/op over repeated runs
- ratios are measured inside one boot; higher is better

| row | baseline cyc/op | candidate cyc/op |
|---|---:|---:|
| clock_mono_trap | 8514.4 | 2235.6 |
| clock_mono_vdso | 7572.7 | 45.9 |
| clock_real_trap | n/a | 2091.2 |
| clock_real_vdso | n/a | 23.5 |
| getpid_uid_gid | 22.7 | 33.6 |
| poll16_empty | 32337.9 | 67190.2 |
| read4_pipe | 161418.2 | 120042.7 |
| read8_memfd | 78544.7 | 56316.4 |
| readv4_pipe | n/a | 85068.2 |
| readv8_memfd | n/a | 35592.5 |
| write4_pipe | 184852.6 | 83918.4 |
| write8_memfd | 78262.5 | 40637.7 |
| writev4_pipe | n/a | 79038.4 |
| writev8_memfd | n/a | 15271.4 |

| within-boot ratio | baseline | candidate |
|---|---:|---:|
| trap clock / vDSO clock | 1.124 | 48.727 |
| 4 writes / writev(4), pipe | n/a | 1.062 |
| 4 reads / readv(4), pipe | n/a | 1.411 |
| 8 writes / writev(8), memfd | n/a | 2.661 |
| 8 reads / readv(8), memfd | n/a | 1.582 |

Candidate features: clock=1, iovec=1, vdso_v2=1

