# Native ABI M1 probe: current

- QEMU TCG guest TSC ticks; minimum latency per op (n=1 rows are paired per-iteration minima)
- ratios are measured inside one boot; higher is better

| row | baseline cyc/op | candidate cyc/op |
|---|---:|---:|
| clock_mono_trap | n/a | 3122.0 |
| clock_mono_vdso | n/a | 185.4 |
| clock_real_trap | n/a | 3135.4 |
| clock_real_vdso | n/a | 190.1 |
| getpid_uid_gid | n/a | 27.8 |
| poll16_empty | n/a | 16694.0 |
| poll64_cheap | n/a | 37406.0 |
| read4_pipe | n/a | 180103.8 |
| read8_memfd | n/a | 30116.0 |
| readv4_pipe | n/a | 174485.5 |
| readv8_memfd | n/a | 19054.0 |
| regpoll16_empty | n/a | 12680.0 |
| regpoll64_cheap | n/a | 22782.0 |
| write4_pipe | n/a | 181742.1 |
| write8_memfd | n/a | 26130.0 |
| writev4_pipe | n/a | 183892.4 |
| writev8_memfd | n/a | 15652.0 |

| within-boot ratio | baseline | candidate |
|---|---:|---:|
| trap clock / vDSO clock | n/a | 16.842 |
| 4 writes / writev(4), pipe | n/a | 0.988 |
| 4 reads / readv(4), pipe | n/a | 1.032 |
| 8 writes / writev(8), memfd | n/a | 1.669 |
| 8 reads / readv(8), memfd | n/a | 1.581 |
| poll(16) empty pipes / registered | n/a | 1.317 |
| poll(64) memfd / registered | n/a | 1.642 |

Candidate features: clock=1, iovec=1, pollset=1, vdso_v2=1, vdso_v3=1

