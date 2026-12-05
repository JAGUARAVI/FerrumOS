# ABI benchmark 2 summary: bench2-after2

- runs: 3 (medians shown)
- cycles are guest TSC ticks under QEMU TCG; the host is shared, so treat absolute cycles as indicative and the within-boot ratio as the measurement.

| workload | native cyc/op | linux cyc/op | linux/native | native range | linux range |
|---|---:|---:|---:|---:|---:|
| getpid (native vDSO page / Linux syscall) | 321.9 | 14582.6 | 45.301 | 48..338 | 13901..18642 |
| gettid | 890.8 | 15366.8 | 17.250 | 324..1681 | 13780..16706 |
| clock_gettime (raw trap) | 25430.0 | 20910.2 | 0.822 | 19586..35798 | 15935..30969 |
| uname | 9851.2 | 76770.6 | 7.793 | 8367..14222 | 75425..92465 |
| open+close /tmp file | 372772.8 | 364413.8 | 0.978 | 269732..465557 | 258258..426077 |
| stat(path) | 199817.9 | 233836.2 | 1.170 | 178617..396420 | 152355..366134 |
| fstat(fd) | 22501.3 | 65169.8 | 2.896 | 8626..26257 | 25391..164343 |
| 1-byte read from open /tmp file | 18378.7 | 27128.9 | 1.476 | 18228..18437 | 20133..40987 |
| 8-byte write to open /tmp file | 68565.6 | 63252.1 | 0.923 | 54945..74537 | 59080..92387 |
| dup+close | 31500.4 | 31315.7 | 0.994 | 28699..36019 | 31305..37393 |
| 512 open fds then close, x4 | 272413.8 | 263027.5 | 0.966 | 215682..397745 | 258758..342958 |
| anonymous mmap 4 KiB | 261112.6 | 2473103.4 | 9.471 | 121733..277544 | 2306410..2523103 |
| 1-byte pipe ping-pong | 539501.2 | 564537.3 | 1.046 | 215819..562598 | 373441..568611 |
| futex WAKE, no waiter | 9845.3 | 31436.7 | 3.193 | 5939..11309 | 30632..38545 |
| 16 x 1-byte read via completion ring | 40346.9 | 58158.7 | 1.441 | 24596..67975 | 46995..77394 |

Ratio is Linux/native, so >1 means the native call was cheaper.

