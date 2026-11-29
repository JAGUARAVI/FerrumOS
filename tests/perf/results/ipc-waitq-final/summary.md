# PTY / AF_UNIX wait-queue benchmark

args: `{'runs': 3, 'lat': 300, 'thr': 524288, 'quick': False, 'tag': 'final', 'out': None, 'no_build': True, 'keep_work': False}`

Both modes run in one boot on the same binary and image; `waitmode` selects the kernel path.

## pty: 1-byte ping-pong latency

| mode | run | n | median us | min us | p90 us | max us |
|---|---|---|---|---|---|---|
| waitq | 0 | 300 | 37 | 21 | 232 | 23843 |
| legacy | 0 | 300 | 43 | 22 | 533 | 25546 |
| legacy | 1 | 300 | 39 | 21 | 92 | 8705 |
| waitq | 1 | 300 | 38 | 21 | 113 | 24117 |
| waitq | 2 | 300 | 41 | 22 | 170 | 14681 |
| legacy | 2 | 300 | 38 | 21 | 105 | 9285 |

waitq across-run median: 38.0 us

legacy across-run median: 39.0 us

## pty: throughput

| mode | run | us | MiB/s |
|---|---|---|---|
| waitq | 0 | 102000 | 4.902 |
| legacy | 0 | 276000 | 1.812 |
| legacy | 1 | 333000 | 1.502 |
| waitq | 1 | 150000 | 3.333 |
| waitq | 2 | 103000 | 4.854 |
| legacy | 2 | 250000 | 2.000 |

waitq median: 4.854 MiB/s

legacy median: 1.812 MiB/s

## unix: 1-byte ping-pong latency

| mode | run | n | median us | min us | p90 us | max us |
|---|---|---|---|---|---|---|
| waitq | 0 | 300 | 36 | 19 | 190 | 12209 |
| legacy | 0 | 300 | 31 | 18 | 73 | 10152 |
| legacy | 1 | 300 | 35 | 19 | 487 | 24712 |
| waitq | 1 | 300 | 35 | 19 | 208 | 25525 |
| waitq | 2 | 300 | 36 | 19 | 585 | 32373 |
| legacy | 2 | 300 | 34 | 19 | 133 | 29604 |

waitq across-run median: 36.0 us

legacy across-run median: 34.0 us

## unix: throughput

| mode | run | us | MiB/s |
|---|---|---|---|
| waitq | 0 | 87000 | 5.747 |
| legacy | 0 | 46000 | 10.870 |
| legacy | 1 | 67000 | 7.463 |
| waitq | 1 | 50000 | 10.000 |
| waitq | 2 | 30000 | 16.667 |
| legacy | 2 | 57000 | 8.772 |

waitq median: 10.000 MiB/s

legacy median: 8.772 MiB/s
