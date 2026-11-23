# Fast-path ABI summary: m1-opt-fast

- runs: 2; cycles/op is the minimum over repeated executions (host-preemption spikes rejected)
- QEMU TCG guest TSC ticks, not silicon cycles

| workload | native cyc/op | linux counterpart | linux cyc/op | linux/native |
|---|---:|---|---:|---:|
| getpid (vDSO page) | 19.0 | getpid | 9586.5 | 505.788 |
| getpid (raw v2 syscall) | 5976.1 | getpid | 9586.5 | 1.604 |
| getpid (lean int 0x80) | 22086.4 | getpid | 9586.5 | 0.434 |
| getppid (vDSO page) | 33.3 | getppid | 7518.4 | 225.612 |
| getppid (raw v2 syscall) | 7570.1 | getppid | 7518.4 | 0.993 |
| getppid (lean int 0x80) | 16130.6 | getppid | 7518.4 | 0.466 |
| uptime (vDSO) vs clock_gettime | 29.7 | clock_gettime | 10215.5 | 343.954 |
| uptime (raw v2 syscall) vs clock_gettime | 6237.7 | clock_gettime | 10215.5 | 1.638 |
| uptime (lean int 0x80) vs clock_gettime | 17533.1 | clock_gettime | 10215.5 | 0.583 |
| ticks (rdtsc) | 86.8 | ticks_rdtsc | 161.4 | 1.859 |
| ticks (raw v2 syscall) vs rdtsc | 7624.1 | ticks_rdtsc | 161.4 | 0.021 |
| ticks (lean int 0x80) vs rdtsc | 16710.9 | ticks_rdtsc | 161.4 | 0.010 |
| read 1 byte (raw v2 syscall) | 6533.4 | read1 | 3962.4 | 0.606 |
| read 1 byte (lean int 0x80) | 11860.0 | read1 | 3962.4 | 0.334 |
| sched_yield (raw v2 syscall) | 616069.7 | yield | 613942.1 | 0.997 |
| sched_yield (lean int 0x80) | 756328.3 | yield | 613942.1 | 0.812 |

All native rows (min cycles/op):

| row | cyc/op |
|---|---:|
| getpid | 19.0 |
| getpid_int80 | 22086.4 |
| getpid_int80only | 22284.7 |
| getpid_syscall | 5976.1 |
| getppid | 33.3 |
| getppid_int80 | 16130.6 |
| getppid_int80only | 15582.1 |
| getppid_syscall | 7570.1 |
| read1_int80 | 11860.0 |
| read1_syscall | 6533.4 |
| spin_control | 8.0 |
| ticks | 86.8 |
| ticks_int80 | 16710.9 |
| ticks_int80only | 11686.0 |
| ticks_syscall | 7624.1 |
| uptime | 29.7 |
| uptime_int80 | 17533.1 |
| uptime_int80only | 17890.6 |
| uptime_syscall | 6237.7 |
| yield_int80 | 756328.3 |
| yield_int80only | 540838.6 |
| yield_syscall | 616069.7 |

All Linux rows (min cycles/op):

| row | cyc/op |
|---|---:|
| clock_gettime | 10215.5 |
| getpid | 9586.5 |
| getppid | 7518.4 |
| read1 | 3962.4 |
| spin_control | 8.8 |
| ticks_rdtsc | 161.4 |
| yield | 613942.1 |

