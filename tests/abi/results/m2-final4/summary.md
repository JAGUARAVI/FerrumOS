# Native ABI M1 probe: m2-final4

- QEMU TCG guest TSC ticks; medians are minimum cycles/op over repeated runs
- ratios are measured inside one boot; higher is better

| row | baseline cyc/op | candidate cyc/op |
|---|---:|---:|
| clock_mono_trap | 19959.9 | 10128.7 |
| clock_mono_vdso | 3890.5 | 675.8 |
| clock_real_trap | 7117.0 | 18682.4 |
| clock_real_vdso | 944.7 | 332.0 |
| getpid_uid_gid | 55.7 | 49.7 |
| poll16_empty | 17076.0 | 18890.0 |
| poll64_cheap | 55302.0 | 42298.0 |
| read4_pipe | 394456.7 | 433418.7 |
| read8_memfd | 29780.0 | 31084.0 |
| readv4_pipe | 511298.9 | 398952.1 |
| readv8_memfd | 18998.0 | 18640.0 |
| regpoll16_empty | 17116.0 | 12228.0 |
| regpoll64_cheap | 55052.0 | 22934.0 |
| write4_pipe | 440654.9 | 355869.5 |
| write8_memfd | 26716.0 | 26474.0 |
| writev4_pipe | 401495.1 | 328880.5 |
| writev8_memfd | 15288.0 | 14242.0 |

| within-boot ratio | baseline | candidate |
|---|---:|---:|
| trap clock / vDSO clock | 5.130 | 14.988 |
| 4 writes / writev(4), pipe | 1.098 | 1.082 |
| 4 reads / readv(4), pipe | 0.771 | 1.086 |
| 8 writes / writev(8), memfd | 1.748 | 1.859 |
| 8 reads / readv(8), memfd | 1.568 | 1.668 |
| poll(16) empty pipes / registered | 0.998 | 1.545 |
| poll(64) memfd / registered | 1.005 | 1.844 |

Candidate features: clock=1, iovec=1, pollset=1, vdso_v2=1, vdso_v3=1

