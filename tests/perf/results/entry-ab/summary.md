# Entry/lifecycle regression: entry-ab

- QEMU TCG guest, smp=1; cycles are guest TSC, minimum over in-guest rounds
- guest TSC 16.092 GHz

| row | baseline cyc/op | candidate cyc/op | ratio base/cand |
|---|---:|---:|---:|
| thread_cj | 16608832 | 8783704 | 1.89x |
| reserve64g | 1370184138 | 357074 | 3837.26x |
| reserve4k | 41050 | 49988 | 0.82x |

| check | baseline | candidate |
|---|---|---|
| default-nice | ok | ok |
| default-priority | ok | ok |
| nice-20-priority | FAIL | ok |
| nice-20-raw | ok | ok |
| nice-order | FAIL | ok |
| nice19-priority | FAIL | ok |
| nice19-raw | ok | ok |
| nice19-runs | FAIL | ok |
| no-priority-drift | FAIL | ok |
| restore | FAIL | ok |
| sleep-keeps-priority | FAIL | ok |

baseline priority checks: 4/11 ok; candidate: 11/11 ok
