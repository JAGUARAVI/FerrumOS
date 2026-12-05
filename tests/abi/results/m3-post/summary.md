# Native ABI M1 probe: m3-post

- QEMU TCG guest TSC ticks; minimum latency per op (n=1 rows are paired per-iteration minima)
- ratios are measured inside one boot; higher is better

| row | baseline cyc/op | candidate cyc/op |
|---|---:|---:|
| clock_mono_trap | n/a | 3035.6 |
| clock_mono_vdso | n/a | 317.1 |
| clock_real_trap | n/a | 20173.0 |
| clock_real_vdso | n/a | 183.3 |
| getpid_uid_gid | n/a | 23.3 |
| poll16_empty | n/a | 17650.0 |
| poll64_cheap | n/a | 41112.0 |
| read4_pipe | n/a | 1280584.9 |
| read8_memfd | n/a | 29382.0 |
| readv4_pipe | n/a | 1011588.9 |
| readv8_memfd | n/a | 17924.0 |
| regpoll16_empty | n/a | 13340.0 |
| regpoll64_cheap | n/a | 23690.0 |
| write4_pipe | n/a | 1869656.3 |
| write8_memfd | n/a | 26208.0 |
| writev4_pipe | n/a | 1481453.0 |
| writev8_memfd | n/a | 14570.0 |

| within-boot ratio | baseline | candidate |
|---|---:|---:|
| trap clock / vDSO clock | n/a | 9.573 |
| 4 writes / writev(4), pipe | n/a | 1.262 |
| 4 reads / readv(4), pipe | n/a | 1.266 |
| 8 writes / writev(8), memfd | n/a | 1.799 |
| 8 reads / readv(8), memfd | n/a | 1.639 |
| poll(16) empty pipes / registered | n/a | 1.323 |
| poll(64) memfd / registered | n/a | 1.735 |

Candidate features: clock=1, iovec=1, pollset=1, vdso_v2=1, vdso_v3=1

