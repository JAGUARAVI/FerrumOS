# Fast-path ABI summary: fast-opt

- runs: 1; cycles/op is the minimum over repeated executions (host-preemption spikes rejected)
- QEMU TCG guest TSC ticks, not silicon cycles

| workload | native cyc/op | linux counterpart | linux cyc/op | linux/native |
|---|---:|---|---:|---:|
| getpid (vDSO page) | 29.0 | getpid | 11589.0 | 399.380 |
| getpid (raw v2 syscall) | 4479.6 | getpid | 11589.0 | 2.587 |
| getpid (lean int 0x80) | 16542.1 | getpid | 11589.0 | 0.701 |
| getppid (vDSO page) | 34.7 | getppid | 28431.6 | 818.792 |
| getppid (raw v2 syscall) | 6352.4 | getppid | 28431.6 | 4.476 |
| getppid (lean int 0x80) | 21947.3 | getppid | 28431.6 | 1.295 |
| uptime (vDSO) vs clock_gettime | 55.5 | clock_gettime | 19720.7 | 355.600 |
| uptime (raw v2 syscall) vs clock_gettime | 5740.2 | clock_gettime | 19720.7 | 3.436 |
| uptime (lean int 0x80) vs clock_gettime | 22151.3 | clock_gettime | 19720.7 | 0.890 |
| ticks (rdtsc) | 114.3 | ticks_rdtsc | 100.8 | 0.882 |
| ticks (raw v2 syscall) vs rdtsc | 10119.6 | ticks_rdtsc | 100.8 | 0.010 |
| ticks (lean int 0x80) vs rdtsc | 25332.4 | ticks_rdtsc | 100.8 | 0.004 |
| read 1 byte (raw v2 syscall) | 2829.7 | read1 | 7131.5 | 2.520 |
| read 1 byte (lean int 0x80) | 7555.8 | read1 | 7131.5 | 0.944 |
| sched_yield (raw v2 syscall) | 589486.8 | yield | 897645.0 | 1.523 |
| sched_yield (lean int 0x80) | 755220.8 | yield | 897645.0 | 1.189 |

All native rows (min cycles/op):

| row | cyc/op |
|---|---:|
| getpid | 29.0 |
| getpid_int80 | 16542.1 |
| getpid_int80only | 13888.2 |
| getpid_syscall | 4479.6 |
| getppid | 34.7 |
| getppid_int80 | 21947.3 |
| getppid_int80only | 19772.7 |
| getppid_syscall | 6352.4 |
| read1_int80 | 7555.8 |
| read1_syscall | 2829.7 |
| spin_control | 17.5 |
| ticks | 114.3 |
| ticks_int80 | 25332.4 |
| ticks_int80only | 20463.5 |
| ticks_syscall | 10119.6 |
| uptime | 55.5 |
| uptime_int80 | 22151.3 |
| uptime_int80only | 18559.4 |
| uptime_syscall | 5740.2 |
| yield_int80 | 755220.8 |
| yield_int80only | 956360.1 |
| yield_syscall | 589486.8 |

All Linux rows (min cycles/op):

| row | cyc/op |
|---|---:|
| clock_gettime | 19720.7 |
| getpid | 11589.0 |
| getppid | 28431.6 |
| read1 | 7131.5 |
| spin_control | 7.5 |
| ticks_rdtsc | 100.8 |
| yield | 897645.0 |

