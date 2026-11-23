# Native ABI M1 probe: gate2

- QEMU TCG guest TSC ticks; medians are minimum cycles/op over repeated runs
- ratios are measured inside one boot; higher is better

| row | baseline cyc/op | candidate cyc/op |
|---|---:|---:|
| clock_mono_trap | n/a | 9089.4 |
| clock_mono_vdso | n/a | 15.9 |
| clock_real_trap | n/a | 4188.8 |
| clock_real_vdso | n/a | 37.6 |
| getpid_uid_gid | n/a | 52.6 |
| poll16_empty | n/a | 89051.0 |
| read4_pipe | n/a | 234822.2 |
| read8_memfd | n/a | 132083.7 |
| readv4_pipe | n/a | 200394.4 |
| readv8_memfd | n/a | 82479.3 |
| write4_pipe | n/a | 210620.3 |
| write8_memfd | n/a | 92551.8 |
| writev4_pipe | n/a | 235082.9 |
| writev8_memfd | n/a | 68452.4 |

| within-boot ratio | baseline | candidate |
|---|---:|---:|
| trap clock / vDSO clock | n/a | 572.531 |
| 4 writes / writev(4), pipe | n/a | 0.896 |
| 4 reads / readv(4), pipe | n/a | 1.172 |
| 8 writes / writev(8), memfd | n/a | 1.352 |
| 8 reads / readv(8), memfd | n/a | 1.601 |

Candidate features: clock=1, iovec=1, vdso_v2=1

