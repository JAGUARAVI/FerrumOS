# Paired native A/B: paired-abi

- 3 paired boots, alternating order
- cycles/op are guest TSC ticks under QEMU TCG; the per-pair delta
  is the measurement because both kernels run in the same session.

| workload | before cyc/op | after cyc/op | before/after |
|---|---:|---:|---:|
| clock_gettime | 18293 | 20138 | 0.91x |
| clock_vdso | 490 | 403 | 1.22x |
| dup_close | 1350 | 9356 | 0.14x |
| fstat | 7427 | 5767 | 1.29x |
| futex_wake | 101048 | 14607 | 6.92x |
| getpid | 42 | 29 | 1.48x |
| gettid | 9830 | 95 | 103.57x |
| manyfd_512x4 | 386227 | 356158 | 1.08x |
| mmap4k | 237553 | 228849 | 1.04x |
| open_close | 385332 | 401437 | 0.96x |
| pipe_pingpong | 715500 | 121755 | 5.88x |
| read1 | 40128 | 4412 | 9.09x |
| ring_read_batch16 | 2838 | 17719 | 0.16x |
| stat_path | 206265 | 290783 | 0.71x |
| uname | 11778 | 18284 | 0.64x |
| write8 | 55209 | 47996 | 1.15x |
