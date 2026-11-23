# Native ABI M1 probe: m2-gate

- QEMU TCG guest TSC ticks; medians are minimum cycles/op over repeated runs
- ratios are measured inside one boot; higher is better

| row | baseline cyc/op | candidate cyc/op |
|---|---:|---:|
| clock_mono_trap | n/a | 7332.3 |
| clock_mono_vdso | n/a | 891.3 |
| clock_real_trap | n/a | 7202.8 |
| clock_real_vdso | n/a | 843.5 |
| getpid_uid_gid | n/a | 74.3 |
| poll16_empty | n/a | 43359.5 |
| read4_pipe | n/a | 221368.4 |
| read8_memfd | n/a | 69176.3 |
| readv4_pipe | n/a | 215869.3 |
| readv8_memfd | n/a | 47598.6 |
| regpoll16_empty | n/a | 27226.6 |
| write4_pipe | n/a | 133470.5 |
| write8_memfd | n/a | 108471.7 |
| writev4_pipe | n/a | 113577.4 |
| writev8_memfd | n/a | 67866.8 |

| within-boot ratio | baseline | candidate |
|---|---:|---:|
| trap clock / vDSO clock | n/a | 8.226 |
| 4 writes / writev(4), pipe | n/a | 1.175 |
| 4 reads / readv(4), pipe | n/a | 1.025 |
| 8 writes / writev(8), memfd | n/a | 1.598 |
| 8 reads / readv(8), memfd | n/a | 1.453 |
| poll(16) / registered poll(16) | n/a | 1.593 |

Candidate features: clock=1, iovec=1, pollset=1, vdso_v2=1, vdso_v3=1

