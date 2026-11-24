# Native ABI M1 probe: current

- QEMU TCG guest TSC ticks; minimum latency per op (n=1 rows are paired per-iteration minima)
- ratios are measured inside one boot; higher is better

| row | baseline cyc/op | candidate cyc/op |
|---|---:|---:|
| clock_mono_trap | n/a | 2698.4 |
| clock_mono_vdso | n/a | 341.6 |
| clock_real_trap | n/a | 2743.5 |
| clock_real_vdso | n/a | 354.9 |
| getpid_uid_gid | n/a | 28.5 |
| poll16_empty | n/a | 15466.0 |
| poll64_cheap | n/a | 37220.0 |
| read4_pipe | n/a | 173555.0 |
| read8_memfd | n/a | 27726.0 |
| readv4_pipe | n/a | 184586.5 |
| readv8_memfd | n/a | 17584.0 |
| regpoll16_empty | n/a | 12184.0 |
| regpoll64_cheap | n/a | 22702.0 |
| write4_pipe | n/a | 175685.4 |
| write8_memfd | n/a | 25056.0 |
| writev4_pipe | n/a | 167854.1 |
| writev8_memfd | n/a | 14578.0 |

| within-boot ratio | baseline | candidate |
|---|---:|---:|
| trap clock / vDSO clock | n/a | 7.900 |
| 4 writes / writev(4), pipe | n/a | 1.047 |
| 4 reads / readv(4), pipe | n/a | 0.940 |
| 8 writes / writev(8), memfd | n/a | 1.719 |
| 8 reads / readv(8), memfd | n/a | 1.577 |
| poll(16) empty pipes / registered | n/a | 1.269 |
| poll(64) memfd / registered | n/a | 1.640 |

Candidate features: clock=1, iovec=1, pollset=1, vdso_v2=1, vdso_v3=1

