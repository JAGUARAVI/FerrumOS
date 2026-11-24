# Fast-path ABI summary: fast-base

- runs: 1; cycles/op is the minimum over repeated executions (host-preemption spikes rejected)
- QEMU TCG guest TSC ticks, not silicon cycles

| workload | native cyc/op | linux counterpart | linux cyc/op | linux/native |
|---|---:|---|---:|---:|
| getpid (vDSO page) | 33.7 | getpid | 65806.2 | 1952.885 |
| getpid (raw v2 syscall) | 50680.1 | getpid | 65806.2 | 1.298 |
| getpid (lean int 0x80) | 61950.2 | getpid | 65806.2 | 1.062 |
| getppid (vDSO page) | 34.2 | getppid | 80321.1 | 2350.453 |
| getppid (raw v2 syscall) | 65626.2 | getppid | 80321.1 | 1.224 |
| getppid (lean int 0x80) | 82470.5 | getppid | 80321.1 | 0.974 |
| uptime (vDSO) vs clock_gettime | 54.2 | clock_gettime | 69751.5 | 1287.737 |
| uptime (raw v2 syscall) vs clock_gettime | 52042.8 | clock_gettime | 69751.5 | 1.340 |
| uptime (lean int 0x80) vs clock_gettime | 94695.2 | clock_gettime | 69751.5 | 0.737 |
| ticks (rdtsc) | 113.2 | ticks_rdtsc | 89.2 | 0.788 |
| ticks (raw v2 syscall) vs rdtsc | 56157.8 | ticks_rdtsc | 89.2 | 0.002 |
| ticks (lean int 0x80) vs rdtsc | 65523.0 | ticks_rdtsc | 89.2 | 0.001 |
| read 1 byte (raw v2 syscall) | 99264.0 | read1 | 94884.8 | 0.956 |
| read 1 byte (lean int 0x80) | 48488.3 | read1 | 94884.8 | 1.957 |
| sched_yield (raw v2 syscall) | 1301982.1 | yield | 1226648.1 | 0.942 |
| sched_yield (lean int 0x80) | 904184.5 | yield | 1226648.1 | 1.357 |

All native rows (min cycles/op):

| row | cyc/op |
|---|---:|
| getpid | 33.7 |
| getpid_int80 | 61950.2 |
| getpid_int80only | 80204.9 |
| getpid_syscall | 50680.1 |
| getppid | 34.2 |
| getppid_int80 | 82470.5 |
| getppid_int80only | 90156.9 |
| getppid_syscall | 65626.2 |
| read1_int80 | 48488.3 |
| read1_syscall | 99264.0 |
| spin_control | 7.7 |
| ticks | 113.2 |
| ticks_int80 | 65523.0 |
| ticks_int80only | 72153.9 |
| ticks_syscall | 56157.8 |
| uptime | 54.2 |
| uptime_int80 | 94695.2 |
| uptime_int80only | 63898.6 |
| uptime_syscall | 52042.8 |
| yield_int80 | 904184.5 |
| yield_int80only | 1223909.6 |
| yield_syscall | 1301982.1 |

All Linux rows (min cycles/op):

| row | cyc/op |
|---|---:|
| clock_gettime | 69751.5 |
| getpid | 65806.2 |
| getppid | 80321.1 |
| read1 | 94884.8 |
| spin_control | 10.5 |
| ticks_rdtsc | 89.2 |
| yield | 1226648.1 |

