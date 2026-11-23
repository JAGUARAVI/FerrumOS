# Fast-path ABI summary: m1-base-fast

- runs: 2; cycles/op is the minimum over repeated executions (host-preemption spikes rejected)
- QEMU TCG guest TSC ticks, not silicon cycles

| workload | native cyc/op | linux counterpart | linux cyc/op | linux/native |
|---|---:|---|---:|---:|
| getpid (vDSO page) | 35.9 | getpid | 2249.1 | 62.628 |
| getpid (raw v2 syscall) | 6051.4 | getpid | 2249.1 | 0.372 |
| getpid (lean int 0x80) | 7979.6 | getpid | 2249.1 | 0.282 |
| getppid (vDSO page) | 26.5 | getppid | 2223.1 | 83.758 |
| getppid (raw v2 syscall) | 4514.1 | getppid | 2223.1 | 0.492 |
| getppid (lean int 0x80) | 11899.0 | getppid | 2223.1 | 0.187 |
| uptime (vDSO) vs clock_gettime | 31.2 | clock_gettime | 11579.2 | 371.108 |
| uptime (raw v2 syscall) vs clock_gettime | 3758.9 | clock_gettime | 11579.2 | 3.080 |
| uptime (lean int 0x80) vs clock_gettime | 10129.2 | clock_gettime | 11579.2 | 1.143 |
| ticks (rdtsc) | 76.7 | ticks_rdtsc | 100.0 | 1.303 |
| ticks (raw v2 syscall) vs rdtsc | 3876.7 | ticks_rdtsc | 100.0 | 0.026 |
| ticks (lean int 0x80) vs rdtsc | 11734.7 | ticks_rdtsc | 100.0 | 0.009 |
| read 1 byte (raw v2 syscall) | 38572.5 | read1 | 9287.6 | 0.241 |
| read 1 byte (lean int 0x80) | 10138.3 | read1 | 9287.6 | 0.916 |
| sched_yield (raw v2 syscall) | 564326.2 | yield | 379545.8 | 0.673 |
| sched_yield (lean int 0x80) | 544619.1 | yield | 379545.8 | 0.697 |

All native rows (min cycles/op):

| row | cyc/op |
|---|---:|
| getpid | 35.9 |
| getpid_int80 | 7979.6 |
| getpid_int80only | 11930.4 |
| getpid_syscall | 6051.4 |
| getppid | 26.5 |
| getppid_int80 | 11899.0 |
| getppid_int80only | 10063.1 |
| getppid_syscall | 4514.1 |
| read1_int80 | 10138.3 |
| read1_syscall | 38572.5 |
| spin_control | 8.2 |
| ticks | 76.7 |
| ticks_int80 | 11734.7 |
| ticks_int80only | 11913.8 |
| ticks_syscall | 3876.7 |
| uptime | 31.2 |
| uptime_int80 | 10129.2 |
| uptime_int80only | 10247.8 |
| uptime_syscall | 3758.9 |
| yield_int80 | 544619.1 |
| yield_int80only | 553029.1 |
| yield_syscall | 564326.2 |

All Linux rows (min cycles/op):

| row | cyc/op |
|---|---:|
| clock_gettime | 11579.2 |
| getpid | 2249.1 |
| getppid | 2223.1 |
| read1 | 9287.6 |
| spin_control | 7.6 |
| ticks_rdtsc | 100.0 |
| yield | 379545.8 |

