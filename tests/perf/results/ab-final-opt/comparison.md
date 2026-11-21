# A/B comparison: baseline vs final optimizations (10 interleaved pairs)

- paired boots: 10
- values are guest TSC cycles/op; ratio = optimized/baseline
- native rows are a control (kernel native path unchanged)

| workload | base cyc/op | opt cyc/op | median ratio | min..max ratio |
|---|---:|---:|---:|---:|
| LINUX/clock_gettime_linuxonly | 1598.5 | 1035.9 | 0.621 | 0.520..1.105 |
| LINUX/futex_eagain_linuxonly | 1104.0 | 1277.0 | 1.037 | 0.903..1.720 |
| LINUX/futex_wake_linuxonly | 1408.6 | 1413.8 | 0.975 | 0.922..1.759 |
| LINUX/getpid | 437.9 | 453.0 | 1.043 | 0.890..1.334 |
| LINUX/getppid | 456.6 | 468.5 | 1.027 | 0.873..1.271 |
| LINUX/mmap32 | 249830937.0 | 258513494.0 | 1.023 | 0.886..1.738 |
| LINUX/mmap4k | 32671.8 | 33476.1 | 1.011 | 0.898..1.718 |
| LINUX/mmap64_linuxonly | 524323264.0 | 526601310.0 | 1.005 | 0.716..1.645 |
| LINUX/open_close_disk | 5563641.4 | 5824731.6 | 1.031 | 0.832..1.387 |
| LINUX/open_close_tmp | 8071.9 | 4836.6 | 0.558 | 0.470..0.836 |
| LINUX/read1_tmp | 2272.0 | 1752.9 | 0.746 | 0.662..1.232 |
| LINUX/read64_disk | 3665183.3 | 3749626.5 | 1.004 | 0.759..1.437 |
| LINUX/touch32 | 926.7 | 959.0 | 1.023 | 0.672..1.566 |
| LINUX/touch64_linuxonly | 924.9 | 929.6 | 0.974 | 0.877..1.477 |
| LINUX/write1_disk | 32537997.5 | 35079246.8 | 0.995 | 0.712..1.159 |
| LINUX/write1_tmp | 2037.9 | 1166.7 | 0.572 | 0.488..0.630 |
| LINUX/write64_disk | 32319728.8 | 34014645.1 | 0.966 | 0.743..1.295 |
| LINUX/write64_tmp | 3699.6 | 2919.1 | 0.779 | 0.670..0.876 |
| LINUX/yield | 794.7 | 824.0 | 1.010 | 0.919..1.789 |
| LINUX/yield2 | 25007035.2 | 25051104.8 | 1.001 | 0.996..1.015 |
| NATIVE/getpid | 2129.9 | 2094.8 | 0.984 | 0.509..1.867 |
| NATIVE/getppid | 2377.9 | 2108.8 | 1.003 | 0.557..1.809 |
| NATIVE/mmap32 | 259354964.0 | 261895731.0 | 1.035 | 0.574..1.811 |
| NATIVE/mmap4k | 35630.5 | 35557.0 | 1.025 | 0.568..1.793 |
| NATIVE/open_close_disk | 7037281.6 | 7252055.7 | 1.010 | 0.787..1.292 |
| NATIVE/open_close_tmp | 18697.8 | 14973.6 | 1.003 | 0.575..1.716 |
| NATIVE/read1_tmp | 6900.5 | 7263.9 | 1.035 | 0.536..1.776 |
| NATIVE/read64_disk | 3835150.7 | 4035825.0 | 1.014 | 0.670..1.388 |
| NATIVE/touch32 | 969.5 | 924.2 | 0.964 | 0.657..1.610 |
| NATIVE/write1_disk | 41450746.6 | 42075791.2 | 0.969 | 0.826..1.438 |
| NATIVE/write1_tmp | 40805.5 | 37688.5 | 0.994 | 0.592..1.899 |
| NATIVE/write64_disk | 35138851.1 | 38750149.5 | 1.047 | 0.754..1.532 |
| NATIVE/write64_tmp | 43367.0 | 61700.9 | 1.043 | 0.559..1.821 |
| NATIVE/yield | 2884.4 | 2536.0 | 0.890 | 0.508..1.554 |
| NATIVE/yield2 | 25069324.1 | 25040602.8 | 1.000 | 0.964..1.005 |
