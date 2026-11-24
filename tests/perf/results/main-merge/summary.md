# Entry/lifecycle regression: main-merge

- QEMU TCG guest, smp=1; cycles are guest TSC, minimum over in-guest rounds
- guest TSC 8.003 GHz

| row | baseline cyc/op | candidate cyc/op | ratio base/cand |
|---|---:|---:|---:|
| thread_cj | 7974771 | 8137755 | 0.98x |
| reserve64g | 279744798 | 465494 | 600.96x |
| reserve4k | 51132 | 45924 | 1.11x |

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
