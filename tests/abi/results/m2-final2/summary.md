# Native ABI M1 probe: m2-final2

- QEMU TCG guest TSC ticks; medians are minimum cycles/op over repeated runs
- ratios are measured inside one boot; higher is better

| row | baseline cyc/op | candidate cyc/op |
|---|---:|---:|
| clock_mono_trap | 3956.7 | 5784.5 |
| clock_mono_vdso | 781.1 | 727.1 |
| clock_real_trap | 4142.7 | 5247.1 |
| clock_real_vdso | 836.5 | 700.9 |
| getpid_uid_gid | 72.9 | 55.9 |
| poll16_empty | 49857.1 | 51470.4 |
| read4_pipe | 121839.7 | 138693.6 |
| read8_memfd | 71901.7 | 64443.6 |
| readv4_pipe | 109034.6 | 110577.4 |
| readv8_memfd | 44845.5 | 41912.0 |
| regpoll16_empty | 45862.5 | 39083.0 |
| write4_pipe | 119588.9 | 104672.3 |
| write8_memfd | 64396.2 | 57221.1 |
| writev4_pipe | 99564.2 | 115648.7 |
| writev8_memfd | 28233.4 | 40881.0 |

| within-boot ratio | baseline | candidate |
|---|---:|---:|
| trap clock / vDSO clock | 5.066 | 7.955 |
| 4 writes / writev(4), pipe | 1.201 | 0.905 |
| 4 reads / readv(4), pipe | 1.117 | 1.254 |
| 8 writes / writev(8), memfd | 2.281 | 1.400 |
| 8 reads / readv(8), memfd | 1.603 | 1.538 |
| poll(16) / registered poll(16) | 1.087 | 1.317 |

Candidate features: clock=1, iovec=1, pollset=1, vdso_v2=1, vdso_v3=1

