# Pipe wait-queue benchmark

args: `{'runs': 3, 'lat': 500, 'thr': 4194304, 'quick': False, 'tag': '2026-11-22', 'out': None, 'no_build': True, 'keep_work': False}`

## 1-byte ping-pong latency

| mode | run | n | median us | min us | p90 us | max us |
|---|---|---|---|---|---|---|
| waitq | 0 | 500 | 140 | 107 | 196 | 1282 |
| legacy | 0 | 500 | 1863 | 325 | 1890 | 5818 |
| legacy | 1 | 500 | 2034 | 291 | 2062 | 3090 |
| waitq | 1 | 500 | 113 | 86 | 150 | 239 |
| waitq | 2 | 500 | 161 | 122 | 209 | 358 |
| legacy | 2 | 500 | 2003 | 1249 | 2042 | 2786 |

waitq across-run median: 140.0 us

legacy across-run median: 2003.0 us

## Throughput

| mode | run | us | MiB/s |
|---|---|---|---|
| waitq | 0 | 560000 | 7.143 |
| legacy | 0 | 2050000 | 1.951 |
| legacy | 1 | 2050000 | 1.951 |
| waitq | 1 | 423000 | 9.456 |
| waitq | 2 | 402000 | 9.950 |
| legacy | 2 | 2051000 | 1.950 |

waitq median: 9.456 MiB/s

legacy median: 1.951 MiB/s
