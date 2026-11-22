# Pipe wait-queue benchmark

args: `{'runs': 1, 'lat': 100, 'thr': 524288, 'quick': True, 'tag': 'gate', 'out': None, 'smp': 1, 'no_build': True, 'keep_work': False}`

## 1-byte ping-pong latency

| mode | run | n | median us | min us | p90 us | max us |
|---|---|---|---|---|---|---|
| waitq | 0 | 100 | 192 | 167 | 272 | 364 |
| legacy | 0 | 100 | 1979 | 1192 | 2202 | 6073 |

waitq across-run median: 192.0 us

legacy across-run median: 1979.0 us

## Throughput

| mode | run | us | MiB/s |
|---|---|---|---|
| waitq | 0 | 55000 | 9.091 |
| legacy | 0 | 259000 | 1.931 |

waitq median: 9.091 MiB/s

legacy median: 1.931 MiB/s
