# A/B comparison: baseline vs final optimizations (10 interleaved pairs, required disk counts)

- paired boots: 10
- values are guest TSC cycles/op; ratio = optimized/baseline
- native rows are a control (kernel native path unchanged)

| workload | base cyc/op | opt cyc/op | median ratio | min..max ratio |
|---|---:|---:|---:|---:|
| LINUX/clock_gettime_linuxonly | 1524.6 | 975.4 | 0.635 | 0.315..1.190 |
| LINUX/futex_eagain_linuxonly | 1101.7 | 1169.4 | 1.043 | 0.538..1.878 |
| LINUX/futex_wake_linuxonly | 1391.7 | 1459.8 | 1.034 | 0.517..1.968 |
| LINUX/getpid | 454.6 | 652.2 | 1.047 | 0.509..1.921 |
| LINUX/getppid | 468.8 | 669.6 | 1.034 | 0.496..2.022 |
| LINUX/mmap32 | 266781010.0 | 252475280.0 | 0.968 | 0.551..1.922 |
| LINUX/mmap4k | 35879.0 | 32569.2 | 0.981 | 0.550..1.924 |
| LINUX/mmap64_linuxonly | 522182367.0 | 553830212.0 | 1.009 | 0.569..1.890 |
| LINUX/open_close_disk | 6290650.6 | 6314641.3 | 1.022 | 0.277..1.361 |
| LINUX/open_close_tmp | 8322.3 | 5834.0 | 0.551 | 0.291..1.003 |
| LINUX/read1_tmp | 3150.3 | 1712.5 | 0.727 | 0.391..0.792 |
| LINUX/read64_disk | 4915311.8 | 4334436.2 | 0.932 | 0.739..1.202 |
| LINUX/touch32 | 943.6 | 940.2 | 1.016 | 0.614..1.509 |
| LINUX/touch64_linuxonly | 921.7 | 923.3 | 1.008 | 0.622..1.624 |
| LINUX/write1_disk | 41380908.9 | 37280045.8 | 0.946 | 0.263..1.212 |
| LINUX/write1_tmp | 3429.5 | 2025.1 | 0.620 | 0.328..1.085 |
| LINUX/write64_disk | 38355157.1 | 36356209.2 | 0.980 | 0.394..1.272 |
| LINUX/write64_tmp | 5779.8 | 4213.5 | 0.768 | 0.426..1.308 |
| LINUX/yield | 819.4 | 845.8 | 1.009 | 0.566..1.787 |
| LINUX/yield2 | 25069373.6 | 25109089.4 | 1.001 | 0.977..1.028 |
| NATIVE/getpid | 3593.7 | 3457.6 | 1.005 | 0.502..1.490 |
| NATIVE/getppid | 3467.0 | 3235.4 | 0.985 | 0.375..1.839 |
| NATIVE/mmap32 | 270765072.0 | 290061426.0 | 0.989 | 0.646..1.759 |
| NATIVE/mmap4k | 37915.7 | 36837.9 | 0.961 | 0.440..1.725 |
| NATIVE/open_close_disk | 6623345.2 | 6656808.8 | 0.981 | 0.842..1.480 |
| NATIVE/open_close_tmp | 23781.8 | 21912.6 | 1.012 | 0.597..1.705 |
| NATIVE/read1_tmp | 8164.3 | 8938.2 | 0.988 | 0.539..1.831 |
| NATIVE/read64_disk | 4477779.3 | 4846931.3 | 1.056 | 0.205..1.324 |
| NATIVE/touch32 | 1019.7 | 961.3 | 1.016 | 0.596..1.571 |
| NATIVE/write1_disk | 44951213.8 | 42661355.7 | 0.998 | 0.790..1.163 |
| NATIVE/write1_tmp | 38238.2 | 36772.1 | 0.989 | 0.512..1.865 |
| NATIVE/write64_disk | 42959026.7 | 41104313.6 | 0.977 | 0.770..1.386 |
| NATIVE/write64_tmp | 39298.7 | 39028.7 | 0.976 | 0.531..1.842 |
| NATIVE/yield | 2966.2 | 2554.9 | 0.871 | 0.460..1.649 |
| NATIVE/yield2 | 25141873.2 | 25059791.9 | 0.998 | 0.992..1.004 |
