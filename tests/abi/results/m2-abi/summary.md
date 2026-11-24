# Native ABI M1 probe: m2-abi

- QEMU TCG guest TSC ticks; medians are minimum cycles/op over repeated runs
- ratios are measured inside one boot; higher is better

| row | baseline cyc/op | candidate cyc/op |
|---|---:|---:|
| clock_mono_trap | 20247.1 | 22409.3 |
| clock_mono_vdso | 3793.3 | 5558.8 |
| clock_real_trap | 9467.7 | 54171.6 |
| clock_real_vdso | 1555.9 | 7314.0 |
| getpid_uid_gid | 52.6 | 2326.5 |
| poll16_empty | 116998.7 | 1127626.4 |
| read4_pipe | 601495.4 | 854210.3 |
| read8_memfd | 359185.4 | 386878.4 |
| readv4_pipe | 790022.9 | 799668.8 |
| readv8_memfd | 197580.3 | 384468.6 |
| regpoll16_empty | 375306.0 | 104295.6 |
| write4_pipe | 445939.1 | 808807.5 |
| write8_memfd | 312494.7 | 519112.9 |
| writev4_pipe | 1158881.9 | 601371.6 |
| writev8_memfd | 150936.0 | 157632.4 |

| within-boot ratio | baseline | candidate |
|---|---:|---:|
| trap clock / vDSO clock | 5.338 | 4.031 |
| 4 writes / writev(4), pipe | 0.385 | 1.345 |
| 4 reads / readv(4), pipe | 0.761 | 1.068 |
| 8 writes / writev(8), memfd | 2.070 | 3.293 |
| 8 reads / readv(8), memfd | 1.818 | 1.006 |
| poll(16) / registered poll(16) | 0.312 | 10.812 |

Candidate features: clock=1, iovec=1, pollset=1, vdso_v2=1, vdso_v3=1

