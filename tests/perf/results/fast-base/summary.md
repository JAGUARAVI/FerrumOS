# Fast-path ABI summary: fast-base

- runs: 1; cycles/op is the minimum over repeated executions (host-preemption spikes rejected)
- QEMU TCG guest TSC ticks, not silicon cycles

| workload | native cyc/op | linux counterpart | linux cyc/op | linux/native |
|---|---:|---|---:|---:|
| getpid (vDSO page) | 35.4 | getpid | 78376.8 | 2216.702 |
| getpid (raw v2 syscall) | 44017.5 | getpid | 78376.8 | 1.781 |
| getpid (lean int 0x80) | 51921.3 | getpid | 78376.8 | 1.510 |
| getppid (vDSO page) | 17.2 | getppid | 89036.8 | 5169.709 |
| getppid (raw v2 syscall) | 43682.5 | getppid | 89036.8 | 2.038 |
| getppid (lean int 0x80) | 80274.6 | getppid | 89036.8 | 1.109 |
| uptime (vDSO) vs clock_gettime | 30.7 | clock_gettime | 58200.3 | 1897.376 |
| uptime (raw v2 syscall) vs clock_gettime | 58289.1 | clock_gettime | 58200.3 | 0.998 |
| uptime (lean int 0x80) vs clock_gettime | 85829.9 | clock_gettime | 58200.3 | 0.678 |
| ticks (rdtsc) | 121.5 | ticks_rdtsc | 97.8 | 0.806 |
| ticks (raw v2 syscall) vs rdtsc | 57755.2 | ticks_rdtsc | 97.8 | 0.002 |
| ticks (lean int 0x80) vs rdtsc | 73577.0 | ticks_rdtsc | 97.8 | 0.001 |
| read 1 byte (raw v2 syscall) | 13511.0 | read1 | 46451.7 | 3.438 |
| read 1 byte (lean int 0x80) | 11104.5 | read1 | 46451.7 | 4.183 |
| sched_yield (raw v2 syscall) | 1179956.7 | yield | 1216916.4 | 1.031 |
| sched_yield (lean int 0x80) | 1218538.1 | yield | 1216916.4 | 0.999 |

All native rows (min cycles/op):

| row | cyc/op |
|---|---:|
| getpid | 35.4 |
| getpid_int80 | 51921.3 |
| getpid_int80only | 63928.5 |
| getpid_syscall | 44017.5 |
| getppid | 17.2 |
| getppid_int80 | 80274.6 |
| getppid_int80only | 59914.8 |
| getppid_syscall | 43682.5 |
| read1_int80 | 11104.5 |
| read1_syscall | 13511.0 |
| spin_control | 6.5 |
| ticks | 121.5 |
| ticks_int80 | 73577.0 |
| ticks_int80only | 73699.9 |
| ticks_syscall | 57755.2 |
| uptime | 30.7 |
| uptime_int80 | 85829.9 |
| uptime_int80only | 44047.7 |
| uptime_syscall | 58289.1 |
| yield_int80 | 1218538.1 |
| yield_int80only | 1076824.6 |
| yield_syscall | 1179956.7 |

All Linux rows (min cycles/op):

| row | cyc/op |
|---|---:|
| clock_gettime | 58200.3 |
| getpid | 78376.8 |
| getppid | 89036.8 |
| read1 | 46451.7 |
| spin_control | 10.1 |
| ticks_rdtsc | 97.8 |
| yield | 1216916.4 |

