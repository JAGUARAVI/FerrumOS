# Pipe wait-queue benchmark

args: `{'runs': 1, 'lat': 100, 'thr': 524288, 'quick': True, 'tag': 'gate', 'out': None, 'smp': 1, 'no_build': True, 'keep_work': False}`

## 1-byte ping-pong latency

| mode | run | n | median us | min us | p90 us | max us |
|---|---|---|---|---|---|---|
| waitq | 0 | 100 | 173 | 146 | 237 | 400 |
| legacy | 0 | 100 | 2013 | 293 | 2107 | 4047 |

waitq across-run median: 173.0 us

legacy across-run median: 2013.0 us

## Throughput

| mode | run | us | MiB/s |
|---|---|---|---|
| waitq | 0 | 67000 | 7.463 |
| legacy | 0 | 260000 | 1.923 |

waitq median: 7.463 MiB/s

legacy median: 1.923 MiB/s
