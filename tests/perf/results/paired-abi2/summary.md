# Paired native A/B: paired-abi2

- 3 paired boots, alternating order
- cycles/op are guest TSC ticks under QEMU TCG; the per-pair delta
  is the measurement because both kernels run in the same session.

| workload | before cyc/op | after cyc/op | before/after |
|---|---:|---:|---:|
| clock_gettime | 28261 | 11890 | 2.38x |
| clock_vdso | 288 | 286 | 1.01x |
| dup_close | 23540 | 21025 | 1.12x |
| fstat | 29610 | 11879 | 2.49x |
| futex_wake | 160053 | 14178 | 11.29x |
| getpid | 146 | 28 | 5.14x |
| gettid | 9787 | 38 | 260.88x |
| manyfd_512x4 | 947276 | 288043 | 3.29x |
| mmap4k | 176411 | 219942 | 0.80x |
| open_close | 641312 | 380046 | 1.69x |
| pipe_pingpong | 1619366 | 159747 | 10.14x |
| read1 | 5756 | 5533 | 1.04x |
| ring_read_batch16 | 1476 | 3188 | 0.46x |
| stat_path | 390515 | 340312 | 1.15x |
| uname | 9870 | 30184 | 0.33x |
| write8 | 57032 | 50765 | 1.12x |
