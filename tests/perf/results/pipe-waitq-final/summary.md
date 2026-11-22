# Pipe wait-queue benchmark

args: `{'runs': 5, 'lat': 500, 'thr': 4194304, 'quick': False, 'tag': 'final', 'out': None, 'smp': 1, 'no_build': True, 'keep_work': False}`

## 1-byte ping-pong latency

| mode | run | n | median us | min us | p90 us | max us |
|---|---|---|---|---|---|---|
| waitq | 0 | 500 | 181 | 87 | 253 | 694 |
| legacy | 0 | 500 | 2004 | 314 | 2149 | 4967 |
| legacy | 1 | 500 | 2015 | 1080 | 2115 | 4277 |
| waitq | 1 | 500 | 169 | 141 | 238 | 2485 |
| waitq | 2 | 500 | 166 | 126 | 324 | 1711 |
| legacy | 2 | 500 | 2003 | 1207 | 2023 | 8011 |
| legacy | 3 | 500 | 2050 | 533 | 2084 | 4440 |
| waitq | 3 | 500 | 174 | 139 | 243 | 3044 |
| waitq | 4 | 500 | 178 | 151 | 836 | 2967 |
| legacy | 4 | 500 | 1885 | 306 | 1964 | 3775 |

waitq across-run median: 174.0 us

legacy across-run median: 2004.0 us

## Throughput

| mode | run | us | MiB/s |
|---|---|---|---|
| waitq | 0 | 761000 | 5.256 |
| legacy | 0 | 2056000 | 1.946 |
| legacy | 1 | 2173000 | 1.841 |
| waitq | 1 | 660000 | 6.061 |
| waitq | 2 | 432000 | 9.259 |
| legacy | 2 | 2051000 | 1.950 |
| legacy | 3 | 2055000 | 1.946 |
| waitq | 3 | 466000 | 8.584 |
| waitq | 4 | 448000 | 8.929 |
| legacy | 4 | 2050000 | 1.951 |

waitq median: 8.584 MiB/s

legacy median: 1.946 MiB/s
