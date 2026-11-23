# Native ABI M1 probe: m1-abi3

- QEMU TCG guest TSC ticks; medians are minimum cycles/op over repeated runs
- ratios are measured inside one boot; higher is better

| row | baseline cyc/op | candidate cyc/op |
|---|---:|---:|
| clock_mono_trap | 9374.2 | 8074.5 |
| clock_mono_vdso | 12348.6 | 15.0 |
| clock_real_trap | n/a | 3595.4 |
| clock_real_vdso | n/a | 39.6 |
| getpid_uid_gid | 46.7 | 23.9 |
| poll16_empty | 105685.8 | 109188.0 |
| read4_pipe | 176224.1 | 271804.9 |
| read8_memfd | 116772.0 | 122711.9 |
| readv4_pipe | n/a | 280659.9 |
| readv8_memfd | n/a | 79259.8 |
| write4_pipe | 282160.4 | 163937.8 |
| write8_memfd | 122608.8 | 117541.8 |
| writev4_pipe | n/a | 275914.6 |
| writev8_memfd | n/a | 75717.2 |

| within-boot ratio | baseline | candidate |
|---|---:|---:|
| trap clock / vDSO clock | 0.759 | 538.799 |
| 4 writes / writev(4), pipe | n/a | 0.594 |
| 4 reads / readv(4), pipe | n/a | 0.968 |
| 8 writes / writev(8), memfd | n/a | 1.552 |
| 8 reads / readv(8), memfd | n/a | 1.548 |

Candidate features: clock=1, iovec=1, vdso_v2=1

