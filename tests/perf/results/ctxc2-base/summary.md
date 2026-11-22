# Context-switch benchmark: ctxc2-base

- kernel: `/tmp/a33c-base-final-kernel.bin`
- runs: 5 (minimum and median across boots)
- PCID reported: False / INVPCID: False / scheduler PCID=False lazy FPU=False
- 4000 switches per sample, 3 samples per row, 2 kernel tasks

| row | min cyc/switch | median of run minima |
|---|---:|---:|
| int | 14002 | 19296 |
| fpu | 13959 | 20053 |
| ab flush+eager int | 18064 | 19267 |
| ab flush+eager fpu | 15691 | 20337 |
| ab flush+lazy int | 7259 | 7793 |
| ab flush+lazy fpu | 19063 | 20643 |
| ab pcid+eager int | 18747 | 19987 |
| ab pcid+eager fpu | 14790 | 19059 |
| ab pcid+lazy int | 4167 | 7760 |
| ab pcid+lazy fpu | 19490 | 20193 |

