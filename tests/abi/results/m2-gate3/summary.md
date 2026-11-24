# Native ABI M1 probe: m2-gate3

- QEMU TCG guest TSC ticks; minimum latency per op (n=1 rows are paired per-iteration minima)
- ratios are measured inside one boot; higher is better

| row | baseline cyc/op | candidate cyc/op |
|---|---:|---:|
| clock_mono_trap | n/a | 30174.2 |
| clock_mono_vdso | n/a | 667.6 |
| clock_real_trap | n/a | 11745.1 |
| clock_real_vdso | n/a | 810.7 |
| getpid_uid_gid | n/a | 47.0 |
| poll16_empty | n/a | 19036.0 |
| poll64_cheap | n/a | 42638.0 |
| read4_pipe | n/a | 308838.1 |
| read8_memfd | n/a | 29544.0 |
| readv4_pipe | n/a | 477928.0 |
| readv8_memfd | n/a | 17472.0 |
| regpoll16_empty | n/a | 12300.0 |
| regpoll64_cheap | n/a | 23070.0 |
| write4_pipe | n/a | 281410.8 |
| write8_memfd | n/a | 26488.0 |
| writev4_pipe | n/a | 226864.2 |
| writev8_memfd | n/a | 14202.0 |

| within-boot ratio | baseline | candidate |
|---|---:|---:|
| trap clock / vDSO clock | n/a | 45.197 |
| 4 writes / writev(4), pipe | n/a | 1.240 |
| 4 reads / readv(4), pipe | n/a | 0.646 |
| 8 writes / writev(8), memfd | n/a | 1.865 |
| 8 reads / readv(8), memfd | n/a | 1.691 |
| poll(16) empty pipes / registered | n/a | 1.548 |
| poll(64) memfd / registered | n/a | 1.848 |

Candidate features: clock=1, iovec=1, pollset=1, vdso_v2=1, vdso_v3=1

