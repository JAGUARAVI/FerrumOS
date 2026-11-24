# Fast-path ABI summary: fast-opt

- runs: 1; cycles/op is the minimum over repeated executions (host-preemption spikes rejected)
- QEMU TCG guest TSC ticks, not silicon cycles

| workload | native cyc/op | linux counterpart | linux cyc/op | linux/native |
|---|---:|---|---:|---:|
| getpid (vDSO page) | 34.1 | getpid | 10032.2 | 294.605 |
| getpid (raw v2 syscall) | 5953.9 | getpid | 10032.2 | 1.685 |
| getpid (lean int 0x80) | 27569.4 | getpid | 10032.2 | 0.364 |
| getppid (vDSO page) | 31.5 | getppid | 30659.9 | 973.612 |
| getppid (raw v2 syscall) | 15391.8 | getppid | 30659.9 | 1.992 |
| getppid (lean int 0x80) | 27714.4 | getppid | 30659.9 | 1.106 |
| uptime (vDSO) vs clock_gettime | 30.7 | clock_gettime | 11767.3 | 383.835 |
| uptime (raw v2 syscall) vs clock_gettime | 3893.1 | clock_gettime | 11767.3 | 3.023 |
| uptime (lean int 0x80) vs clock_gettime | 20226.5 | clock_gettime | 11767.3 | 0.582 |
| ticks (rdtsc) | 401.6 | ticks_rdtsc | 80.9 | 0.201 |
| ticks (raw v2 syscall) vs rdtsc | 4725.5 | ticks_rdtsc | 80.9 | 0.017 |
| ticks (lean int 0x80) vs rdtsc | 28381.5 | ticks_rdtsc | 80.9 | 0.003 |
| read 1 byte (raw v2 syscall) | 5298.6 | read1 | 6105.8 | 1.152 |
| read 1 byte (lean int 0x80) | 8462.3 | read1 | 6105.8 | 0.722 |
| sched_yield (raw v2 syscall) | 642325.5 | yield | 824523.4 | 1.284 |
| sched_yield (lean int 0x80) | 1000151.7 | yield | 824523.4 | 0.824 |

All native rows (min cycles/op):

| row | cyc/op |
|---|---:|
| getpid | 34.1 |
| getpid_int80 | 27569.4 |
| getpid_int80only | 20117.9 |
| getpid_syscall | 5953.9 |
| getppid | 31.5 |
| getppid_int80 | 27714.4 |
| getppid_int80only | 30300.6 |
| getppid_syscall | 15391.8 |
| read1_int80 | 8462.3 |
| read1_syscall | 5298.6 |
| spin_control | 8.1 |
| ticks | 401.6 |
| ticks_int80 | 28381.5 |
| ticks_int80only | 16066.4 |
| ticks_syscall | 4725.5 |
| uptime | 30.7 |
| uptime_int80 | 20226.5 |
| uptime_int80only | 31529.9 |
| uptime_syscall | 3893.1 |
| yield_int80 | 1000151.7 |
| yield_int80only | 1098406.2 |
| yield_syscall | 642325.5 |

All Linux rows (min cycles/op):

| row | cyc/op |
|---|---:|
| clock_gettime | 11767.3 |
| getpid | 10032.2 |
| getppid | 30659.9 |
| read1 | 6105.8 |
| spin_control | 11.0 |
| ticks_rdtsc | 80.9 |
| yield | 824523.4 |

