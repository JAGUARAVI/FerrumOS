# Native ABI M1 probe: m2-gate2

- QEMU TCG guest TSC ticks; minimum latency per op (n=1 rows are paired per-iteration minima)
- ratios are measured inside one boot; higher is better

| row | baseline cyc/op | candidate cyc/op |
|---|---:|---:|
| clock_mono_trap | n/a | 9158.6 |
| clock_mono_vdso | n/a | 333.2 |
| clock_real_trap | n/a | 39237.0 |
| clock_real_vdso | n/a | 620.1 |
| getpid_uid_gid | n/a | 23.3 |
| poll16_empty | n/a | 19138.0 |
| poll64_cheap | n/a | 42628.0 |
| read4_pipe | n/a | 364649.7 |
| read8_memfd | n/a | 29686.0 |
| readv4_pipe | n/a | 364884.0 |
| readv8_memfd | n/a | 17582.0 |
| regpoll16_empty | n/a | 12366.0 |
| regpoll64_cheap | n/a | 23082.0 |
| write4_pipe | n/a | 396632.1 |
| write8_memfd | n/a | 26904.0 |
| writev4_pipe | n/a | 518950.2 |
| writev8_memfd | n/a | 14286.0 |

| within-boot ratio | baseline | candidate |
|---|---:|---:|
| trap clock / vDSO clock | n/a | 27.488 |
| 4 writes / writev(4), pipe | n/a | 0.764 |
| 4 reads / readv(4), pipe | n/a | 0.999 |
| 8 writes / writev(8), memfd | n/a | 1.883 |
| 8 reads / readv(8), memfd | n/a | 1.688 |
| poll(16) empty pipes / registered | n/a | 1.548 |
| poll(64) memfd / registered | n/a | 1.847 |

Candidate features: clock=1, iovec=1, pollset=1, vdso_v2=1, vdso_v3=1

