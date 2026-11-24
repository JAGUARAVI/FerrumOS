# Native ABI M1 probe: phase0

- QEMU TCG guest TSC ticks; medians are minimum cycles/op over repeated runs
- ratios are measured inside one boot; higher is better

| row | baseline cyc/op | candidate cyc/op |
|---|---:|---:|
| clock_mono_trap | n/a | 9645.5 |
| clock_mono_vdso | n/a | 30.0 |
| clock_real_trap | n/a | 7331.3 |
| clock_real_vdso | n/a | 19.1 |
| getpid_uid_gid | n/a | 50.2 |
| poll16_empty | n/a | 202686.3 |
| read4_pipe | n/a | 239703.0 |
| read8_memfd | n/a | 204171.9 |
| readv4_pipe | n/a | 162259.9 |
| readv8_memfd | n/a | 168963.7 |
| write4_pipe | n/a | 197870.1 |
| write8_memfd | n/a | 161141.7 |
| writev4_pipe | n/a | 202598.0 |
| writev8_memfd | n/a | 82736.1 |

| within-boot ratio | baseline | candidate |
|---|---:|---:|
| trap clock / vDSO clock | n/a | 321.966 |
| 4 writes / writev(4), pipe | n/a | 0.977 |
| 4 reads / readv(4), pipe | n/a | 1.477 |
| 8 writes / writev(8), memfd | n/a | 1.948 |
| 8 reads / readv(8), memfd | n/a | 1.208 |

Candidate features: clock=1, iovec=1, vdso_v2=1

