# Context-switch benchmark: ctxc2-opt

- kernel: `/tmp/a33c-opt-final-kernel.bin`
- runs: 5 (minimum and median across boots)
- PCID reported: False / INVPCID: False / scheduler PCID=False lazy FPU=True
- 4000 switches per sample, 3 samples per row, 2 kernel tasks

| row | min cyc/switch | median of run minima |
|---|---:|---:|
| int | 3888 | 4399 |
| fpu | 11110 | 13326 |
| ab flush+eager int | 10602 | 11325 |
| ab flush+eager fpu | 10513 | 11489 |
| ab flush+lazy int | 3933 | 4472 |
| ab flush+lazy fpu | 10547 | 13149 |
| ab pcid+eager int | 10462 | 10924 |
| ab pcid+eager fpu | 10544 | 11092 |
| ab pcid+lazy int | 3938 | 4239 |
| ab pcid+lazy fpu | 10653 | 11830 |

