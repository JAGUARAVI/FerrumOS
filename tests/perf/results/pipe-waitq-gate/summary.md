# Pipe wait-queue benchmark

args: `{'runs': 1, 'lat': 100, 'thr': 524288, 'quick': True, 'tag': 'gate', 'out': None, 'smp': 1, 'no_build': True, 'keep_work': False}`

## 1-byte ping-pong latency

| mode | run | n | median us | min us | p90 us | max us |
|---|---|---|---|---|---|---|
| waitq | 0 | 100 | 166 | 119 | 228 | 364 |
| legacy | 0 | 100 | 2011 | 211 | 2071 | 4097 |

waitq across-run median: 166.0 us

legacy across-run median: 2011.0 us

## Throughput

| mode | run | us | MiB/s |
|---|---|---|---|
| waitq | 0 | 62000 | 8.065 |
| legacy | 0 | 260000 | 1.923 |

waitq median: 8.065 MiB/s

legacy median: 1.923 MiB/s
